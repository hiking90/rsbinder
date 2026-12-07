// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Helpers the integration tests share; each test binary uses a subset.
#![allow(dead_code, reason = "each test binary uses a subset")]

use rsbinder_aidl::{parse_document, AidlError, Generator, SourceContext};
use similar::{ChangeTag, TextDiff};
use std::path::PathBuf;

/// Generated Rust for `input` parsed as `test.aidl`, sync and outside the runtime crate.
pub fn try_generate(input: &str) -> Result<String, AidlError> {
    let ctx = SourceContext::new("test.aidl", input);
    let document = parse_document(&ctx)?;
    Generator::new(false, false)
        .document(&document)
        .map(|res| res.1)
}

/// [`try_generate`] for input that must generate.
pub fn generate(input: &str) -> String {
    try_generate(input).expect("generate")
}

/// Asserts the two texts are equal after trimming, printing a line diff first.
pub fn assert_same_text(actual: &str, expect: &str) {
    let diff = TextDiff::from_lines(actual.trim(), expect.trim());
    for change in diff.iter_all_changes() {
        let sign = match change.tag() {
            ChangeTag::Delete => "- ",
            ChangeTag::Insert => "+ ",
            ChangeTag::Equal => "  ",
        };
        print!("{sign}{change}");
    }
    assert_eq!(actual.trim(), expect.trim());
}

/// Generates `input` and asserts the output is `expect`.
pub fn aidl_generator(input: &str, expect: &str) -> Result<(), Box<dyn std::error::Error>> {
    assert_same_text(&try_generate(input)?, expect);
    Ok(())
}

/// The error parsing `input` as `filename` ends in.
pub fn expect_parse_error(input: &str, filename: &str) -> AidlError {
    let ctx = SourceContext::new(filename, input);
    match parse_document(&ctx) {
        Err(e) => e,
        Ok(_) => panic!("Expected parse error but parsing succeeded"),
    }
}

/// The error generation ends in for `input`, which must parse.
pub fn expect_generation_error(input: &str, filename: &str) -> AidlError {
    let ctx = SourceContext::new(filename, input);
    let doc = parse_document(&ctx).expect("parsing should succeed for this test");
    match Generator::new(false, false).document(&doc) {
        Err(e) => e,
        Ok(_) => panic!("Expected generation error but generation succeeded"),
    }
}

/// Per-test dir under the target dir: tests cannot clobber each other or the system temp dir.
pub fn scratch_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The parser warnings `input` produces.
pub fn warnings_for(input: &str) -> Vec<String> {
    let ctx = SourceContext::new("test.aidl", input);
    let doc = parse_document(&ctx).expect("parse should succeed");
    doc.warnings.iter().map(|w| w.message.clone()).collect()
}
