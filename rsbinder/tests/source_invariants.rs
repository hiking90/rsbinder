//! Source-level invariants enforced at test time.
//!
//! These tests don't exercise runtime behavior — they pin down
//! structural facts about the rsbinder source tree that load-bearing
//! comments depend on. A new caller of an invariant-protected function
//! flips the test red until the audit named in the invariant is
//! performed.
//!
//! Nine remain: refuted prose, the one slot un-push, the files a
//! byte-order primitive may appear in, the method surface of
//! `CommandStream`, the places a raw fd number becomes an fd, the
//! public types whose drop ends something, the library threads made by
//! a call that panics, the places an async API chooses its thread, and
//! the library's death links held as `DeathLink` —
//! each a closed set, not an enumeration of ways to get it wrong. The call sites of the layer split
//! are not scanned: L2 is `src/command_stream.rs`'s `CommandStream`, whose
//! private field leaves the L1 wire codec unreachable from the command
//! stream's callers.
//!
//! # Refuted prose
//!
//! `prose_does_not_restate_refuted_shutdown_claims` rejects phrases the code contradicts,
//! each of the kind a serve-loop rustdoc or the CHANGELOG tends to state: the serve loop's
//! `Ok(())` is reached by a local `RpcSession::close_session` exactly as by a peer close, and
//! what a transport `shutdown` does to bytes already received is platform- and
//! backend-dependent (macOS discards the kernel queue, Linux keeps it, `mem` keeps it like
//! Linux by design, a transport may hold a buffered leftover). The same claim tends to be restated
//! in several places and corrected in one, so the test pins every `.rs` under `src/` plus
//! `CHANGELOG.md` and the book's migration guides (`book/src/migrating-*.md`): a restatement
//! trips the build rather than the next reviewer. Rephrase,
//! don't route around — if a phrase is needed to state something *true*, narrow the phrase in
//! the test.
//!
//! # The slot un-push
//!
//! A slot leaves the pool only with the whole session (`on_session_dead`, `session` module doc
//! "Session end"), with one exception (`session` module doc "Slot pool" "Leaving"): a
//! server's callback slot whose connection-init write never reached the client.
//! `SlotClaim::retire` is the one un-push: it takes the slot out of the pool while this thread
//! still claims it, so no other sender can pick it and end the session on its failure.
//!
//! The compiler holds most of this. The slot vector is the private field of `SlotPool`, in
//! `rpc/session.rs`'s child module `slot_pool`, whose API pushes, iterates and indexes and
//! removes only through `unpush_retired` and `clear_at_session_end`. Only that module builds a
//! `ConnSlot` or a `SlotPool`, so a pooled slot cannot be overwritten with a new one. A whole
//! pool can: `ConnState::slots` is assignable, so the pool of a second `ConnState` would replace
//! it. What the compiler cannot see is who calls the two removals and that constructor.
//! `slot_unpush_has_exactly_one_path` pins one call site each, matched as a whole word so a path
//! call counts: `unpush_retired` in `retire`, `clear_at_session_end` in `on_session_dead`,
//! `retire` itself in `add_callback_slot_and_init`, and `ConnState::new` in `with_shared`. It
//! also pins the module's surface — its `fn` count, one `Vec<ConnSlot>` (the field), no child
//! module, no `derive` (a `Default` would let `mem::take` empty a pool), `SlotPool`'s field
//! and `ConnSlot`'s `_pooled` private — so a method that hands the vector out or removes a slot
//! another way is a deliberate edit here. Swapping the pools of two live sessions is not
//! checked.
//!
//! A NEW un-push of a slot the peer holds as a working connection, or one that carried a
//! frame, brings back the partial session that plan 2-24 removed: the peer's books count
//! frames on it (a oneway number, a `DEC_STRONG`, a reply) that the session would then go on
//! without, or the peer sends on it and ends the session later. It MUST end the session instead
//! (`fail_session`). The scan reads `rpc/session.rs` and each out-of-file child module it
//! declares (that list is pinned too), whatever their `cfg`, so a `#[cfg(test)]` caller counts
//! as well: change the test deliberately rather than route around it.
//!
//! # Byte order
//!
//! L1 (the parcel wire) is little-endian on every host while L2 (the `BC_*`/`BR_*` command
//! stream) and L3 (the UAPI structs) are native, so `byte_order_primitives_stay_pinned`
//! pins which files may spell a byte-order primitive — native, big-endian or little-endian.
//!
//! # `CommandStream`
//!
//! `CommandStream` (in `src/command_stream.rs`) keeps the L1 wire codec out of the L2 command
//! stream by exposing no L1 method. Nothing in the language stops a 16th `fn` there from
//! forwarding one, from handing `&mut self.0` back out, or from declaring a child module that
//! reaches the private field from its own file, so `command_stream_exposes_no_new_forward`
//! pins all three counts: they move only for a deliberate edit.
//!
//! # Raw fd numbers
//!
//! A kernel parcel closes the fds it holds as `OwnedFd`s, never an fd rebuilt
//! from the object bytes (`parcel` module doc "Kernel fds"). That holds only
//! while no other code turns a number read from those bytes into an fd, or
//! closes it, which the type system cannot see: `from_raw_fd`, `borrow_raw`,
//! rustix's `io::close` and `libc::close` take any `i32`.
//! `raw_fd_numbers_become_fds_only_at_the_pinned_sites` lists every call of
//! the first two in `src/`, by file and enclosing `fn`, test code included,
//! and allows none of the closes (any `io::close` or `libc::close` path,
//! `use rustix::io::close` included, and a free `close(` call, which a grouped
//! `use rustix::io::{close, ..}` leaves on no line naming its path). The two
//! in `parcel.rs` are the driver-buffer adoption and the `from_ipc_parts`
//! read; the third is a test taking back the number its own `into_raw_fd`
//! released, which does not come from a parcel.
//! A new site — a second adoption, or a close of an fd named by the
//! bytes — must be argued for here.
//!
//! # Drop with an effect
//!
//! A public type whose drop ends what the value was made for (a stream, a
//! subscription, a registration) carries a type-level `#[must_use = "..."]`
//! that says what ends, so `add_accessor_provider(..)?;` or
//! `Publisher::events().build()?;` in statement position warns: a type-level
//! `must_use` reaches through `?`, a `Future`'s does not reach the concrete
//! type. `types_whose_drop_ends_something_are_must_use` scans `rsbinder`,
//! `rsbinder-fmq` and `rsbinder-topic`. Each listed type must exist, each in
//! `MUST_USE` must carry the attribute, and each `pub struct` with a `Drop`
//! impl in its own file must be listed in `MUST_USE` or in `EXEMPT` with the
//! reason. A type whose drop effect comes from a field has no `Drop` impl of
//! its own, so the scan does not find it: add it to `MUST_USE` by hand.
//!
//! # Thread creation
//!
//! `std::thread::spawn` and a `thread::scope`'s `spawn` panic when the OS
//! refuses a thread, which is the environment failing, not the caller: the
//! library makes its threads with `thread::Builder` and returns the error to
//! a direct caller, or logs it where no caller waits (a kernel-requested
//! looper). `library_threads_are_made_by_builder` finds either call in the
//! code of `rsbinder`, `rsbinder-fmq` and `rsbinder-topic` — the path with or
//! without `(`, so a `use std::thread::spawn;` line counts, and a free
//! `spawn(` / `scope(` call, which a grouped `use std::thread::{self, spawn}`
//! leaves on no line naming its path — outside a file
//! named `*tests.rs` and outside a `mod .. {` under a `cfg` naming `test`,
//! and allows only the sites in its list. The list is empty: every library
//! thread is made by `thread::Builder`. A site that has to stay — a call
//! whose failure no caller could receive — goes into the list with the
//! reason, as the `Drop` exemptions above carry theirs.
//!
//! # Async thread choice
//!
//! An async API called on a thread that is handling a transaction runs its
//! whole binder operation inline on that thread, so the kernel can route
//! every call it makes to a peer thread that waits for the handler's reply,
//! and an RPC session can drive a nested call on the thread that holds the
//! outer one (`BinderAsyncPool` trait doc, *Which thread a transact runs
//! on*). Off a transaction it goes to the blocking pool. One function makes
//! that choice, `__spawn_transact` (`binder_async.rs`); the crate's lookups
//! and `connect_async` reach it through `rt::blocking_op`. A new async API
//! that calls `spawn_blocking` or the pool's `spawn` itself, or branches on
//! `is_handling_transaction()` itself, would make the choice a second time
//! and can lose the rule (a call from a pool thread leaves the handler's
//! transaction chain). `async_apis_choose_their_thread_in_one_place` finds
//! the words `spawn_blocking` and `is_handling_transaction` (a `use`, an
//! alias or a call) outside their `fn` definitions, and every
//! `<pool>::spawn(` call whose owner is `Tokio`, `P`, `BinderAsyncPool>` or
//! `__RsbPool`, in `rsbinder`, `rsbinder-fmq` and `rsbinder-topic`, with the
//! test-code mask of the thread-creation test, and allows only its list:
//! `Tokio::spawn`, the decision itself and its `P::spawn` arm, the public
//! `is_handling_transaction` wrapper and its re-export, `LocalCallGuard::enter`
//! (whether a local call opens an in-process frame, not a thread choice), and
//! the two `Reconnecting` refusals. It checks text, not the thread a transaction
//! leaves from: a thread made with `thread::Builder` that sends a lookup is
//! not seen.
//!
//! # Death links
//!
//! A death link the library holds is a `DeathLink`, whose drop unlinks and
//! drops the binder and the recipient under `catch_unwind` (plan 18 U1). A hand-written unlink
//! in a `Drop` is where a poisoned lock or a proxy's own drop panicking would
//! unwind, and an unwind out of a drop during another one aborts.
//! `death_links_go_through_death_link` finds every `unlink_to_death(` and
//! `unlink_to_death_arc(` call, as a method (`.`) or a path (`::`), in the
//! code of `rsbinder` and `rsbinder-topic`, with the test-code mask of the
//! thread-creation test, fails unless it finds the one in `DeathLink::drop`, and
//! allows only `death.rs` (the link itself), `binder.rs` (the `_arc`
//! forwarders), `hub/accessor_16.rs` (an `IBinder` that forwards) and
//! `bridge.rs`, whose entries hold the remote weakly and so cannot be a
//! `DeathLink`, which holds it strongly.

use std::fs;
use std::path::{Path, PathBuf};

fn count_call_sites(src_root: &Path, needle: &str) -> Vec<(PathBuf, usize)> {
    let mut hits = Vec::new();
    visit(src_root, &mut |path, content| {
        for (i, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("///") || trimmed.starts_with("//!") || trimmed.starts_with("//")
            {
                continue;
            }
            // Code only: a 0-budget pin must not trip on a needle named in a trailing comment.
            let code = line.split("//").next().unwrap_or(line);
            if code.contains(needle) {
                hits.push((path.to_path_buf(), i + 1));
            }
        }
    });
    hits
}

fn visit<F: FnMut(&Path, &str)>(dir: &Path, f: &mut F) {
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            visit(&path, f);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            if let Ok(content) = fs::read_to_string(&path) {
                f(&path, &content);
            }
        }
    }
}

/// Rejects prose in `src/`, CHANGELOG and migration guides the code contradicts; see module doc.
#[test]
fn prose_does_not_restate_refuted_shutdown_claims() {
    const FORBIDDEN: &[&str] = &[
        // Peer-agency shorthands for an end of stream that either side reaches.
        "until the peer closes",
        "until peer closes",
        "peer closed (clean)",
        "peer that closed cleanly",
        // Absolute claims about what `shutdown` does to received bytes.
        "drops neither",
        "discards neither",
    ];
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let src_root = manifest.join("src");
    if !src_root.is_dir() {
        eprintln!("skipping: sources not reachable at {}", src_root.display());
        return;
    }
    // Line 0 = found only after joining lines (a phrase wrapped across rustdoc lines).
    let mut hits: Vec<(PathBuf, usize, &str)> = Vec::new();
    let mut scan = |path: &Path, content: &str| {
        for (i, line) in content.lines().enumerate() {
            for phrase in FORBIDDEN {
                if line.contains(phrase) {
                    hits.push((path.to_path_buf(), i + 1, phrase));
                }
            }
        }
        let joined = content
            .split_whitespace()
            .filter(|w| !matches!(*w, "///" | "//!" | "//"))
            .collect::<Vec<_>>()
            .join(" ");
        for phrase in FORBIDDEN {
            let per_line = hits
                .iter()
                .any(|(p, l, ph)| p == path && *l > 0 && ph == phrase);
            if !per_line && joined.contains(phrase) {
                hits.push((path.to_path_buf(), 0, phrase));
            }
        }
    };
    visit(&src_root, &mut scan);
    let changelog = manifest.join("../CHANGELOG.md");
    if let Ok(content) = fs::read_to_string(&changelog) {
        scan(&changelog, &content);
    }
    if let Ok(entries) = fs::read_dir(manifest.join("../book/src")) {
        for path in entries.flatten().map(|e| e.path()) {
            let is_guide = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("migrating-") && n.ends_with(".md"));
            if let (true, Ok(content)) = (is_guide, fs::read_to_string(&path)) {
                scan(&path, &content);
            }
        }
    }
    assert!(
        hits.is_empty(),
        "prose restates a refuted shutdown claim — see this test's doc: {hits:#?}"
    );
}

/// Pins the slot pool's removal call sites and surface; see module doc "The slot un-push".
#[test]
fn slot_unpush_has_exactly_one_path() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    // A binary pushed to a device cannot see the baked-in sources; host builds always can.
    if !src_root.is_dir() {
        eprintln!("skipping: sources not reachable at {}", src_root.display());
        return;
    }
    // Only `session.rs` and its out-of-file child modules see the private pool and `SlotClaim`.
    let rpc_dir = src_root.join("rpc");
    let session_src = fs::read_to_string(rpc_dir.join("session.rs")).expect("rpc/session.rs");
    let lines: Vec<&str> = session_src.lines().map(code_only).collect();
    let mut failures = Vec::new();
    let children = out_of_file_children(&lines);
    if children != ["ref_accounting_tests.rs", "peer_watch_tests.rs"] {
        failures.push(format!("`session`'s out-of-file children: {children:?}"));
    }
    let child_srcs: Vec<(String, String)> = children
        .into_iter()
        .map(|rel| {
            let src = fs::read_to_string(rpc_dir.join(&rel)).unwrap_or_default();
            (rel, src)
        })
        .collect();
    for (word, home) in [
        ("unpush_retired", "fn retire("),
        ("clear_at_session_end", "fn on_session_dead("),
        ("retire", "fn add_callback_slot_and_init("),
        ("ConnState::new", "fn with_shared("),
    ] {
        for (rel, src) in &child_srcs {
            let child: Vec<&str> = src.lines().map(code_only).collect();
            let sites = word_sites(&child, word);
            if !sites.is_empty() {
                failures.push(format!("`{word}` in child `{rel}` at lines {sites:?}"));
            }
        }
        match word_sites(&lines, word).as_slice() {
            [line] => {
                let enclosing = enclosing_fn(&lines, *line);
                if !enclosing.is_some_and(|l| l.contains(home)) {
                    failures.push(format!("`{word}` at line {line} is in {enclosing:?}"));
                }
            }
            sites => failures.push(format!("`{word}` has call sites at lines {sites:?}")),
        }
    }
    match lines.iter().position(|l| l.starts_with("mod slot_pool {")) {
        None => failures.push("`mod slot_pool {` is gone".to_string()),
        Some(start) => {
            let len = lines[start..].iter().position(|l| *l == "}");
            let body = &lines[start..=start + len.expect("`slot_pool`'s closing brace")];
            for (needle, want) in [
                ("fn ", 10),
                ("Vec<ConnSlot>", 1),
                ("mod ", 1),
                ("#[derive", 0),
                ("pub(super) struct SlotPool(Vec<ConnSlot>);", 1),
            ] {
                let got = body.iter().filter(|l| l.contains(needle)).count();
                if got != want {
                    failures.push(format!("`{needle}` in `slot_pool`: {got}, not {want}"));
                }
            }
            // The private field and the one literal that fills it: a `pub` on it drops one.
            let pooled = body
                .iter()
                .filter(|l| l.trim_start().starts_with("_pooled: (),"));
            if pooled.count() != 2 {
                failures.push("`_pooled` is no longer private to `slot_pool`".to_string());
            }
        }
    }
    assert!(
        failures.is_empty(),
        "the slot pool's removals or surface moved: {failures:#?}\n\
         INVARIANT: the one slot un-push is SlotClaim::retire, called only \
         for a callback slot whose connection-init write failed; every \
         other slot leaves the pool only with the session (fail_session / \
         close). See this test's doc."
    );
}

/// Files of the `mod x;` items in `rpc/session.rs`'s `lines`, relative to `rpc/`.
fn out_of_file_children(lines: &[&str]) -> Vec<String> {
    let mut children = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(item) = line.trim().strip_suffix(';') else {
            continue;
        };
        let public = item
            .split_once(" mod ")
            .filter(|(vis, _)| vis.starts_with("pub"));
        let Some(name) = item.strip_prefix("mod ").or(public.map(|(_, n)| n)) else {
            continue;
        };
        let path = lines[..i]
            .iter()
            .rev()
            .map(|l| l.trim())
            .take_while(|l| l.starts_with("#["))
            .find_map(|l| l.strip_prefix("#[path = \"")?.strip_suffix("\"]"));
        children.push(path.map_or_else(|| format!("session/{name}.rs"), str::to_string));
    }
    children
}

/// `line` without its comment, or empty for a comment line.
fn code_only(line: &str) -> &str {
    match line.trim_start().starts_with("//") {
        true => "",
        false => line.split("//").next().unwrap_or(line),
    }
}

/// 1-based lines holding `word` as a whole identifier, once per use; its `fn` definition is not.
fn word_sites(lines: &[&str], word: &str) -> Vec<usize> {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut sites = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        for (at, _) in line.match_indices(word) {
            let before = &line[..at];
            let after = &line[at + word.len()..];
            let whole = !before.ends_with(ident) && !after.starts_with(ident);
            if whole && !before.ends_with("fn ") {
                sites.push(i + 1);
            }
        }
    }
    sites
}

/// The nearest `fn` line at or above 1-based `line`.
fn enclosing_fn<'a>(lines: &[&'a str], line: usize) -> Option<&'a str> {
    lines[..line]
        .iter()
        .rev()
        .map(|l| l.trim_start())
        .find(|l| {
            let private = l.starts_with("fn ") || l.starts_with("unsafe fn ");
            private || (l.starts_with("pub") && l.contains(" fn "))
        })
}

/// Pins where byte-order primitives appear; see module doc "Byte order".
#[test]
fn byte_order_primitives_stay_pinned() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    if !src_root.is_dir() {
        eprintln!("skipping: sources not reachable at {}", src_root.display());
        return;
    }

    struct Pin {
        needle: &'static str,
        /// True when a hit outside `files` fails too: the primitive belongs nowhere else.
        tree_wide: bool,
        files: &'static [(&'static str, usize)],
    }

    let pins = [
        Pin {
            needle: "_ne_bytes",
            tree_wide: true,
            files: &[
                // `NativeScalar` (2) + `Debug` dump (1) + tests: what stays native (3), L3 fd (2).
                ("parcel.rs", 8),
                // `FlatBinderObject` L3 codec, union accessors (10) + layout/byte-order tests (6).
                ("binder_object.rs", 16),
                // `TransactionData`'s L3 codec and `target` accessors (15) + layout tests (8).
                ("transaction_data.rs", 23),
                // The broker in the driver's place (plan 21) reads and writes L2 streams as the
                // driver: its codec and refusals (22) + the L2 streams its tests write (37).
                ("broker_driver.rs", 59),
            ],
        },
        Pin {
            // Java reliable-PFD comm-socket status, which AOSP peeks BIG_ENDIAN; not parcel wire.
            needle: "_be_bytes",
            tree_wide: true,
            files: &[("file_descriptor.rs", 1)],
        },
        Pin {
            // None anywhere: the L3 structs have field-by-field codecs, not a raw-bytes view.
            needle: "transmute",
            tree_wide: true,
            files: &[("parcelable.rs", 0)],
        },
        Pin {
            // L2 is native: an LE re-encode reaches the driver byte-swapped even via `write_cmd`.
            needle: "_le_bytes",
            tree_wide: false,
            files: &[("thread_state.rs", 0), ("command_stream.rs", 0)],
        },
        Pin {
            // The same re-encoding without a byte array: `to_le()`, `from_le(..)`, `write_le(..)`.
            needle: "_le(",
            tree_wide: false,
            files: &[("thread_state.rs", 0), ("command_stream.rs", 0)],
        },
        Pin {
            // And the spelling that names no endianness at all.
            needle: "swap_bytes",
            tree_wide: false,
            files: &[("thread_state.rs", 0), ("command_stream.rs", 0)],
        },
    ];

    let mut failures = Vec::new();
    for pin in &pins {
        let needle = pin.needle;
        let hits = count_call_sites(&src_root, needle);
        for (suffix, want) in pin.files {
            // A 0-budget pin would pass silently if its file moved; pin existence too.
            if !src_root.join(suffix).is_file() {
                failures.push(format!(
                    "`{needle}`: pinned file {suffix} no longer exists under src/"
                ));
            }
            let got = hits.iter().filter(|(p, _)| p.ends_with(suffix)).count();
            if got != *want {
                failures.push(format!(
                    "`{needle}` in {suffix}: expected {want}, found {got}"
                ));
            }
        }
        if !pin.tree_wide {
            continue;
        }
        let stray: Vec<_> = hits
            .iter()
            .filter(|(p, _)| !pin.files.iter().any(|(suffix, _)| p.ends_with(suffix)))
            .collect();
        if !stray.is_empty() {
            failures.push(format!(
                "`{needle}` appeared in an unlisted file: {stray:#?}"
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "a pinned byte-order primitive moved — see this test's doc:\n{}",
        failures.join("\n")
    );
}

/// Pins every `from_raw_fd` / `borrow_raw` call in `src/`, allows no raw close; module doc.
#[test]
fn raw_fd_numbers_become_fds_only_at_the_pinned_sites() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    if !src_root.is_dir() {
        eprintln!("skipping: sources not reachable at {}", src_root.display());
        return;
    }
    // (file under `src/`, enclosing `fn` line prefix), one entry per call.
    const PINNED: &[(&str, &str)] = &[
        // The one adoption: the fds the binder driver installed for a received buffer.
        ("parcel.rs", "pub(crate) unsafe fn from_driver_buffer("),
        // A `from_ipc_parts` caller keeps each FD object's fd open (its `# Safety`).
        ("parcel.rs", "fn kernel_fd_at("),
        // A test taking back the fd `into_raw_fd` released.
        ("file_descriptor.rs", "fn test_parcel_file_descriptor("),
        // The broker in the driver's place borrows a `BC_TRANSACTION`'s fds for its `sendmsg`.
        ("broker_driver.rs", "unsafe fn transaction<'a>("),
    ];
    let mut found: Vec<(String, String)> = Vec::new();
    visit(&src_root, &mut |path, content| {
        let lines: Vec<&str> = content.lines().map(code_only).collect();
        let rel = path.strip_prefix(&src_root).unwrap().to_string_lossy();
        let rel = rel.replace('\\', "/");
        for (i, line) in lines.iter().enumerate() {
            // A close is never pinned, so each one is reported as unpinned.
            let calls = ["from_raw_fd(", "borrow_raw(", "io::close", "libc::close"]
                .iter()
                .map(|needle| line.matches(needle).count())
                .sum::<usize>();
            // A free `close(` after a grouped `use`; `.close(`, `X::close(`, `fn close(` are not.
            let bare_close = line
                .match_indices("close(")
                .filter(|&(at, _)| {
                    let before = &line[..at];
                    !before.ends_with(|c: char| c.is_alphanumeric() || "_.:".contains(c))
                        && !before.ends_with("fn ")
                })
                .count();
            let calls = calls + bare_close;
            let enclosing = enclosing_fn(&lines, i + 1).unwrap_or("<no fn>");
            for _ in 0..calls {
                found.push((rel.clone(), enclosing.to_string()));
            }
        }
    });
    let mut missing = Vec::new();
    for (file, prefix) in PINNED {
        match found
            .iter()
            .position(|(p, f)| p == file && f.starts_with(prefix))
        {
            Some(at) => drop(found.swap_remove(at)),
            None => missing.push(format!("{file}: {prefix}")),
        }
    }
    assert!(
        found.is_empty() && missing.is_empty(),
        "a raw fd number becomes an fd somewhere new, or a pinned site moved — see this \
         test's doc.\nunpinned: {found:#?}\nmissing: {missing:#?}"
    );
}

/// Pins `CommandStream`'s `fn`, `self.0` and `mod` counts; see module doc "`CommandStream`".
#[test]
fn command_stream_exposes_no_new_forward() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    if !src_root.is_dir() {
        eprintln!("skipping: sources not reachable at {}", src_root.display());
        return;
    }
    let path = src_root.join("command_stream.rs");
    assert!(
        path.is_file(),
        "command_stream.rs is gone — point this gate at the L2 type's new home"
    );
    for (needle, want) in [("self.0", 14), ("fn ", 15), ("mod ", 0)] {
        let got = count_call_sites(&src_root, needle)
            .iter()
            .filter(|(p, _)| p == &path)
            .count();
        assert_eq!(
            got, want,
            "`{needle}` in command_stream.rs: expected {want}, found {got}. \
             A method — or a child module, which is a descendant and so reaches \
             the private field — that gets at the inner `Parcel` re-opens the L1 \
             codec to every one of the command stream's call sites — argue for it \
             here."
        );
    }
}

/// Pins which public types with a drop effect are `#[must_use]`; module doc "Drop with an effect".
#[test]
fn types_whose_drop_ends_something_are_must_use() {
    // (crate, file under `src/`, type).
    const MUST_USE: &[(&str, &str, &str)] = &[
        ("rsbinder", "bridge.rs", "Rewrap"),
        ("rsbinder", "death.rs", "DeathLink"),
        ("rsbinder", "entry/server.rs", "Server"),
        ("rsbinder", "entry/server.rs", "ServerGuard"),
        (
            "rsbinder",
            "hub/accessor_register.rs",
            "AccessorProviderHandle",
        ),
        // Its `Drop` is `WatchGuard`'s, so the scan below cannot find it.
        ("rsbinder", "hub/mod.rs", "ServiceWatch"),
        ("rsbinder", "reconnect.rs", "Reconnecting"),
        ("rsbinder", "rpc/server.rs", "RpcServerHandle"),
        ("rsbinder", "rt/tokio_rt.rs", "DeathSignal"),
        ("rsbinder", "stream/mod.rs", "Receiver"),
        ("rsbinder", "stream/mod.rs", "Sink"),
        ("rsbinder-fmq", "shm/spin.rs", "SpinSlot"),
        ("rsbinder-topic", "named.rs", "NamedSubscriber"),
        ("rsbinder-topic", "publisher.rs", "LoanMut"),
        ("rsbinder-topic", "publisher.rs", "Publisher"),
        ("rsbinder-topic", "resolve.rs", "Advertisement"),
        ("rsbinder-topic", "resolve.rs", "Watch"),
        ("rsbinder-topic", "subscriber.rs", "Subscriber"),
    ];
    const EXEMPT: &[(&str, &str, &str)] = &[
        // The drop gives back memory, a mapping or a reference, which an unused value never needed.
        ("rsbinder", "parcel.rs", "Parcel"),
        ("rsbinder", "process_state.rs", "ProcessState"),
        ("rsbinder", "proxy.rs", "ProxyHandle"),
        ("rsbinder", "rpc/proxy.rs", "RpcProxy"),
        ("rsbinder", "shared_memory/dealer.rs", "Allocation"),
        ("rsbinder-fmq", "shm/mapping.rs", "Mapping"),
        // Unpins a record; `recv_sample()?;` skipping one is legitimate.
        ("rsbinder-topic", "sample.rs", "Sample"),
        // Returned in an `Arc`, which a type-level `must_use` does not reach; the handle is.
        ("rsbinder", "rpc/server.rs", "RpcServer"),
    ];
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut failures = Vec::new();
    for krate in ["rsbinder", "rsbinder-fmq", "rsbinder-topic"] {
        let src_root = workspace.join(krate).join("src");
        if !src_root.is_dir() {
            eprintln!(
                "skipping {krate}: sources not reachable at {}",
                src_root.display()
            );
            continue;
        }
        let listed =
            |list: &[(&str, &str, &str)], rel: &str, ty: &str| list.contains(&(krate, rel, ty));
        for (_, rel, ty) in MUST_USE.iter().chain(EXEMPT).filter(|e| e.0 == krate) {
            let src = fs::read_to_string(src_root.join(rel)).unwrap_or_default();
            let lines: Vec<&str> = src.lines().collect();
            match pub_struct_line(&lines, ty) {
                None => failures.push(format!("{krate}/src/{rel}: no `pub struct {ty}`")),
                Some(at) if listed(MUST_USE, rel, ty) && !has_must_use(&lines, at) => {
                    failures.push(format!("{krate}/src/{rel}: `{ty}` has no `#[must_use`"))
                }
                Some(_) => {}
            }
        }
        visit(&src_root, &mut |path, content| {
            let rel = path.strip_prefix(&src_root).unwrap().to_string_lossy();
            let rel = rel.replace('\\', "/");
            let lines: Vec<&str> = content.lines().collect();
            for ty in drop_impls(&lines) {
                let public = pub_struct_line(&lines, &ty).is_some();
                if public && !listed(MUST_USE, &rel, &ty) && !listed(EXEMPT, &rel, &ty) {
                    failures.push(format!(
                        "{krate}/src/{rel}: `{ty}` has a `Drop`, not listed"
                    ));
                }
            }
        });
    }
    assert!(
        failures.is_empty(),
        "a public type with a drop effect is not pinned — see this test's doc:\n{}",
        failures.join("\n")
    );
}

/// 0-based line of `pub struct {ty}` followed by a non-identifier character.
fn pub_struct_line(lines: &[&str], ty: &str) -> Option<usize> {
    let head = format!("pub struct {ty}");
    lines.iter().position(|l| {
        l.trim_start()
            .strip_prefix(&head)
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
    })
}

/// Whether the doc and attribute lines right above line `at` hold `#[must_use`.
fn has_must_use(lines: &[&str], at: usize) -> bool {
    lines[..at]
        .iter()
        .rev()
        .map(|l| l.trim())
        .take_while(|l| !l.is_empty() && (l.starts_with("///") || !l.ends_with(['}', ';'])))
        .any(|l| l.starts_with("#[must_use"))
}

/// The types named by `impl .. Drop for X` lines.
fn drop_impls(lines: &[&str]) -> Vec<String> {
    lines
        .iter()
        .map(|l| code_only(l).trim_start())
        .filter(|l| l.starts_with("impl"))
        .filter_map(|l| l.split_once("Drop for ").map(|(_, rest)| rest))
        .map(|rest| {
            rest.chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect()
        })
        .collect()
}

/// `rpc/peer_watch.rs` names no session; its `signal` is `the_watcher_keeps_no_session_alive`'s.
#[test]
fn the_peer_watch_refers_to_no_session() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    if !src_root.is_dir() {
        eprintln!("skipping: sources not reachable at {}", src_root.display());
        return;
    }
    let src = fs::read_to_string(src_root.join("rpc/peer_watch.rs")).expect("rpc/peer_watch.rs");
    for line in src.lines().map(code_only) {
        for word in ["RpcSession", "SharedSession", "Weak"] {
            assert!(!line.contains(word), "`{word}` in {line}");
        }
    }
}

/// Pins the library's panicking thread creations; see module doc "Thread creation".
#[test]
fn library_threads_are_made_by_builder() {
    // (crate, file under `src/`, enclosing `fn` line prefix), one entry per call.
    const PINNED: &[(&str, &str, &str)] = &[];
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found: Vec<(String, String, String)> = Vec::new();
    for krate in ["rsbinder", "rsbinder-fmq", "rsbinder-topic"] {
        let src_root = workspace.join(krate).join("src");
        if !src_root.is_dir() {
            eprintln!(
                "skipping {krate}: sources not reachable at {}",
                src_root.display()
            );
            continue;
        }
        visit(&src_root, &mut |path, content| {
            if path.to_string_lossy().ends_with("tests.rs") {
                return;
            }
            let rel = path.strip_prefix(&src_root).unwrap().to_string_lossy();
            let rel = rel.replace('\\', "/");
            let lines: Vec<&str> = content.lines().map(code_only).collect();
            let test = test_module_lines(&lines);
            for (i, line) in lines.iter().enumerate() {
                // No `(`: a `use std::thread::spawn;` line counts, as does the free call after it.
                let paths =
                    line.matches("thread::spawn").count() + line.matches("thread::scope").count();
                let free = ["spawn(", "scope("]
                    .iter()
                    .flat_map(|word| line.match_indices(word))
                    .filter(|&(at, _)| {
                        let before = &line[..at];
                        !before.ends_with(|c: char| c.is_alphanumeric() || "_.:".contains(c))
                            && !before.ends_with("fn ")
                    })
                    .count();
                let calls = paths + free;
                if test[i] || calls == 0 {
                    continue;
                }
                let enclosing = enclosing_fn(&lines, i + 1).unwrap_or("<no fn>").to_string();
                for _ in 0..calls {
                    found.push((krate.to_string(), rel.clone(), enclosing.clone()));
                }
            }
        });
    }
    let mut missing = Vec::new();
    for (krate, file, prefix) in PINNED {
        match found
            .iter()
            .position(|(k, p, f)| k == krate && p == file && f.starts_with(prefix))
        {
            Some(at) => drop(found.swap_remove(at)),
            None => missing.push(format!("{krate}/src/{file}: {prefix}")),
        }
    }
    assert!(
        found.is_empty() && missing.is_empty(),
        "a library thread is made by a call that panics on failure, or a pinned site moved — \
         use `thread::Builder` and return the error; see this test's doc.\n\
         unpinned: {found:#?}\nmissing: {missing:#?}"
    );
}

/// Keeps the library's unlinks behind `DeathLink`; see module doc "Death links".
#[test]
fn death_links_go_through_death_link() {
    const ALLOWED: &[(&str, &str)] = &[
        ("rsbinder", "death.rs"),
        ("rsbinder", "binder.rs"),
        ("rsbinder", "hub/accessor_16.rs"),
        ("rsbinder", "bridge.rs"),
    ];
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = Vec::new();
    // `DeathLink::drop`'s own unlink: a scan that no longer sees it sees nothing.
    let mut pinned = false;
    for krate in ["rsbinder", "rsbinder-topic"] {
        let src_root = workspace.join(krate).join("src");
        if !src_root.is_dir() {
            eprintln!(
                "skipping {krate}: sources not reachable at {}",
                src_root.display()
            );
            continue;
        }
        visit(&src_root, &mut |path, content| {
            if path.to_string_lossy().ends_with("tests.rs") {
                return;
            }
            let rel = path.strip_prefix(&src_root).unwrap().to_string_lossy();
            let rel = rel.replace('\\', "/");
            let allowed = ALLOWED.iter().any(|&(k, f)| k == krate && f == rel);
            let lines: Vec<&str> = content.lines().map(code_only).collect();
            let test = test_module_lines(&lines);
            for (i, line) in lines.iter().enumerate() {
                // A method call or a path call (`IBinder::unlink_to_death(&b, w)`), not a `fn`.
                let unlinks = ["unlink_to_death(", "unlink_to_death_arc("]
                    .iter()
                    .flat_map(|word| line.match_indices(word))
                    .filter(|&(at, _)| line[..at].ends_with(['.', ':']))
                    .count();
                if test[i] || unlinks == 0 {
                    continue;
                }
                if krate == "rsbinder"
                    && rel == "death.rs"
                    && enclosing_fn(&lines, i + 1).is_some_and(|f| f.starts_with("fn drop("))
                {
                    pinned = true;
                }
                if !allowed {
                    found.push(format!("{krate}/src/{rel}:{}", i + 1));
                }
            }
        });
    }
    assert!(
        found.is_empty() && pinned,
        "an unlink outside `DeathLink`, or `DeathLink::drop`'s unlink moved; hold the link as a \
         `DeathLink`, see this test's doc:\nunpinned: {found:#?}\npinned found: {pinned}"
    );
}

/// Pins where an async API may choose its thread; see module doc "Async thread choice".
#[test]
fn async_apis_choose_their_thread_in_one_place() {
    // (crate, file under `src/`, needle, enclosing `fn` line prefix), one entry per site.
    const PINNED: &[(&str, &str, &str, &str)] = &[
        // The pool itself: reached only through `__spawn_transact`'s off-transaction arm.
        ("rsbinder", "rt/tokio_rt.rs", "spawn_blocking", "fn spawn<"),
        // The decision, and its off-transaction arm.
        (
            "rsbinder",
            "binder_async.rs",
            "is_handling_transaction",
            "pub fn __spawn_transact",
        ),
        (
            "rsbinder",
            "binder_async.rs",
            "::spawn(",
            "pub fn __spawn_transact",
        ),
        // The public wrapper over `thread_state`'s predicate, and its re-export.
        (
            "rsbinder",
            "native.rs",
            "is_handling_transaction",
            "pub fn is_handling_transaction",
        ),
        ("rsbinder", "lib.rs", "is_handling_transaction", "<no fn>"),
        // Not an async API: whether a local call opens an in-process frame.
        (
            "rsbinder",
            "thread_state.rs",
            "is_handling_transaction",
            "pub(crate) fn enter",
        ),
        // Not an async API: whether a shell command comes from this process itself.
        (
            "rsbinder",
            "shell.rs",
            "is_handling_transaction",
            "fn own_call",
        ),
        // `Reconnecting` refuses to wait in a handler (`WouldBlock`); it picks no thread.
        (
            "rsbinder",
            "reconnect.rs",
            "is_handling_transaction",
            "pub async fn connected",
        ),
        (
            "rsbinder",
            "reconnect.rs",
            "is_handling_transaction",
            "fn acquire",
        ),
    ];
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found: Vec<(String, String, &str, String)> = Vec::new();
    for krate in ["rsbinder", "rsbinder-fmq", "rsbinder-topic"] {
        let src_root = workspace.join(krate).join("src");
        if !src_root.is_dir() {
            eprintln!(
                "skipping {krate}: sources not reachable at {}",
                src_root.display()
            );
            continue;
        }
        visit(&src_root, &mut |path, content| {
            if path.to_string_lossy().ends_with("tests.rs") {
                return;
            }
            let rel = path.strip_prefix(&src_root).unwrap().to_string_lossy();
            let rel = rel.replace('\\', "/");
            let lines: Vec<&str> = content.lines().map(code_only).collect();
            let test = test_module_lines(&lines);
            // Whole words: a `use`, an `as` alias and a method call on a runtime all count.
            let mut sites: Vec<(usize, &str)> = Vec::new();
            for needle in ["spawn_blocking", "is_handling_transaction"] {
                sites.extend(word_sites(&lines, needle).into_iter().map(|l| (l, needle)));
            }
            // A direct pool call skips the decision as surely as `spawn_blocking` does.
            for (i, line) in lines.iter().enumerate() {
                for (at, _) in line.match_indices("::spawn(") {
                    let owner = &line[..at];
                    let ident = |c: char| c.is_alphanumeric() || c == '_';
                    let pool = ["BinderAsyncPool>", "__RsbPool"]
                        .iter()
                        .any(|o| owner.ends_with(o))
                        || ["Tokio", "P"].iter().any(|o| {
                            owner.ends_with(o) && !owner[..owner.len() - o.len()].ends_with(ident)
                        });
                    if pool {
                        sites.push((i + 1, "::spawn("));
                    }
                }
            }
            for (line, needle) in sites {
                if test[line - 1] {
                    continue;
                }
                let enclosing = enclosing_fn(&lines, line).unwrap_or("<no fn>").to_string();
                found.push((krate.to_string(), rel.clone(), needle, enclosing));
            }
        });
    }
    let mut missing = Vec::new();
    for (krate, file, needle, prefix) in PINNED {
        match found.iter().position(|(k, p, n, f)| {
            k == krate && p == file && n == needle && f.starts_with(prefix)
        }) {
            Some(at) => drop(found.swap_remove(at)),
            None => missing.push(format!("{krate}/src/{file}: {needle} in {prefix}")),
        }
    }
    assert!(
        found.is_empty() && missing.is_empty(),
        "an async API picks its own thread, or a pinned site moved — route the blocking work \
         through `rt::blocking_op` / `__spawn_transact`; see this test's doc.\n\
         unpinned: {found:#?}\nmissing: {missing:#?}"
    );
}

/// For each line, whether it lies in a `mod .. {` whose attributes hold a `cfg` naming `test`.
fn test_module_lines(lines: &[&str]) -> Vec<bool> {
    let mut mask = vec![false; lines.len()];
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let indent = &line[..line.len() - line.trim_start().len()];
        let is_mod = line.trim_end().ends_with('{')
            && (line.trim_start().starts_with("mod ") || line.contains(" mod "));
        let attrs = lines[..i]
            .iter()
            .rev()
            .map(|l| l.trim())
            .take_while(|l| !l.is_empty() && !l.ends_with(['}', ';']))
            .collect::<Vec<_>>()
            .join(" ");
        let words = attrs.split(|c: char| !(c.is_alphanumeric() || c == '_'));
        let cfg_test = attrs.contains("cfg(") && words.into_iter().any(|w| w == "test");
        if !(is_mod && cfg_test) {
            i += 1;
            continue;
        }
        let close = format!("{indent}}}");
        let end = lines[i..]
            .iter()
            .position(|l| *l == close)
            .map_or(lines.len(), |n| i + n + 1);
        mask[i..end].fill(true);
        i = end;
    }
    mask
}
