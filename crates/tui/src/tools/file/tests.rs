use super::*;
use serde_json::json;
use std::time::Duration;

#[test]
fn translate_legacy_file_input_fails_closed_on_unknown_target_and_non_object() {
    let error = translate_legacy_file_input(
        "File",
        Some("read"),
        "delete",
        &json!({"path": "notes.txt"}),
    )
    .expect_err("unknown canonical target must fail closed");
    assert!(
        error
            .to_string()
            .contains("no canonical translation is defined"),
        "{error}"
    );

    let error =
        translate_legacy_file_input("read_file", None, "read", &json!(["not", "an", "object"]))
            .expect_err("non-object input must fail closed");
    assert!(
        error.to_string().contains("input must be an object"),
        "{error}"
    );
}

#[tokio::test]
async fn missing_pdf_path_precedes_unavailable_helper() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let input = temporary.path().join("missing.pdf");
    let missing = temporary.path().join("definitely-not-pdftotext");
    let error = read_pdf_if_detected(
        &input,
        None,
        super::super::pdf::PdfTextCommand::test(missing.as_os_str(), Duration::from_secs(1), None),
    )
    .await
    .expect_err("missing path must fail before the missing helper is launched");

    match error {
        ToolError::ExecutionFailed { message, .. } => {
            assert!(message.contains("Failed to read"), "{message}");
            assert!(message.contains("missing.pdf"), "{message}");
        }
        other => panic!("expected ordinary read failure, got {other:?}"),
    }
}

#[tokio::test]
async fn read_file_missing_pdftotext_is_a_failed_typed_outcome() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let missing = temporary.path().join("definitely-not-pdftotext");
    let input = temporary.path().join("input.pdf");
    std::fs::write(&input, b"%PDF-1.7\n%%EOF").expect("fixture");

    let error = read_pdf_with_command(
        &input,
        None,
        super::super::pdf::PdfTextCommand::test(missing.as_os_str(), Duration::from_secs(1), None),
    )
    .await
    .expect_err("missing helper must fail the tool call");
    let payload = match &error {
        ToolError::NotAvailable { message } => {
            serde_json::from_str::<Value>(message).expect("structured unavailable payload")
        }
        other => panic!("unexpected error: {other:?}"),
    };
    assert_eq!(payload["type"], "binary_unavailable");
    assert_eq!(
        crate::tools::spec::ToolExecutionOutcome::from_legacy(Err(error)).status,
        crate::tools::spec::ToolTerminalStatus::Failed
    );
}

#[test]
fn contract_read_exact_line_limit_with_terminal_newline_is_not_truncated() {
    let content = (0..READ_MAX_LINES)
        .map(|index| format!("line-{index}"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let window = contract_read_window(&content);
    assert!(!window.truncated_by_lines);
    assert!(!window.truncated_by_bytes);
    assert_eq!(window.shown_lines, READ_MAX_LINES);
    assert_eq!(window.content, content);
}

#[test]
fn contract_read_byte_limit_keeps_only_complete_utf8_lines() {
    let first = "é".repeat(20_000);
    let second = "z".repeat(20_000);
    let window = contract_read_window(&format!("{first}\n{second}\n"));
    assert!(window.truncated_by_bytes);
    assert_eq!(window.shown_lines, 1);
    assert_eq!(window.content, first);
    assert!(std::str::from_utf8(window.content.as_bytes()).is_ok());
}

#[tokio::test]
async fn contract_read_reports_huge_first_line_with_exact_bash_fallback() {
    let temporary = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        temporary.path().join("huge.txt"),
        "x".repeat(READ_MAX_BYTES + 1),
    )
    .expect("fixture");
    let context = ToolContext::new(temporary.path());
    let result = ReadFileTool::execute_contract_read(json!({"path": "huge.txt"}), &context)
        .await
        .expect("read result");
    assert_eq!(
        result.content,
        "[Line 1 is 50.0KB, exceeds 50.0KB limit. Use bash: sed -n '1p' huge.txt | head -c 51200]"
    );
}

/// `read` on a binary container used to decode the bytes lossily and return
/// 50KB of replacement characters (live session 2026-10-24: a `.pptx` zip
/// came back as mojibake with no warning). Binary payloads are refused with a
/// pointer to an extractor; text with a stray invalid byte keeps the lossy
/// tolerance.
#[tokio::test]
async fn contract_read_refuses_binary_payloads_but_keeps_lossy_text() {
    let temporary = tempfile::tempdir().expect("tempdir");
    // A minimal zip local-file header (what .pptx/.docx/.xlsx start with).
    let mut zip = b"PK\x03\x04\x14\x00\x00\x00\x08\x00".to_vec();
    zip.extend([0xA7u8; 64]);
    std::fs::write(temporary.path().join("deck.pptx"), &zip).expect("fixture");
    // UTF-16LE "你好" with a BOM is not UTF-8 either. Both UTF-16 fixtures are
    // NUL-free on purpose: ASCII-range code units would carry a NUL and the
    // NUL arm alone would satisfy the refusal, leaving the BOM arms unpinned.
    std::fs::write(
        temporary.path().join("notes.txt"),
        b"\xFF\xFE\x60\x4F\x7D\x59",
    )
    .expect("fixture");
    // UTF-16BE BOM: the FE FF prefix arm, equally NUL-free.
    std::fs::write(temporary.path().join("be.txt"), b"\xFE\xFF\x4F\x60\x59\x7D").expect("fixture");
    // UTF-8 text with one truncated multibyte sequence: still text.
    std::fs::write(temporary.path().join("caf.txt"), b"caf\xC3\nnext line\n").expect("fixture");
    // Latin-1 text with a lone `ÿ` (0xFF) mid-stream: still text, not a BOM.
    std::fs::write(
        temporary.path().join("latin1.txt"),
        b"na\xEFve \xFF\nnext line\n",
    )
    .expect("fixture");
    // A UTF-8 BOM is text (it decodes to U+FEFF), and a NUL exactly past the
    // 8 KiB sniff window is outside the heuristic — both stay reads.
    std::fs::write(
        temporary.path().join("utf8bom.txt"),
        b"\xEF\xBB\xBFplain text\n",
    )
    .expect("fixture");
    let mut late_nul = vec![b'a'; 8192];
    late_nul.push(0);
    std::fs::write(temporary.path().join("late-nul.txt"), &late_nul).expect("fixture");
    let context = ToolContext::new(temporary.path());

    for name in ["deck.pptx", "notes.txt", "be.txt"] {
        let error = ReadFileTool::execute_contract_read(json!({"path": name}), &context)
            .await
            .expect_err("binary payloads are refused")
            .to_string();
        assert!(
            error.contains(name)
                && error.contains("binary file")
                && error.contains("read returns text or inline images, never raw binary")
                && error.contains("Identify it with `file`")
                && error.contains("unzip")
                && error.contains("hand the file to a role that can extract it"),
            "{name}: {error}"
        );
    }

    for name in ["caf.txt", "latin1.txt"] {
        let result = ReadFileTool::execute_contract_read(json!({"path": name}), &context)
            .await
            .expect("lossy text read");
        assert!(
            result.content.contains('\u{FFFD}') && result.content.contains("next line"),
            "{name}: {}",
            result.content
        );
    }
    for name in ["utf8bom.txt", "late-nul.txt"] {
        let result = ReadFileTool::execute_contract_read(json!({"path": name}), &context)
            .await
            .expect("a UTF-8 BOM and a NUL past the sniff window are text");
        assert!(
            result.content.contains("text") || result.content.contains('a'),
            "{name}: {}",
            result.content
        );
    }
}

#[tokio::test]
async fn write_summary_counts_utf8_bytes_not_utf16_units() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let context = ToolContext::new(temporary.path());
    let result = WriteFileTool::execute_contract_write(
        json!({"path": "cjk.txt", "content": "写"}),
        &context,
    )
    .await
    .expect("write result");
    // `写` is 3 UTF-8 bytes but 1 UTF-16 code unit: the reported count must
    // equal the bytes actually on disk.
    assert!(
        result
            .content
            .contains("Successfully wrote 3 bytes to cjk.txt"),
        "{}",
        result.content
    );
    assert_eq!(
        std::fs::metadata(temporary.path().join("cjk.txt"))
            .expect("written file")
            .len(),
        3
    );
}

/// Under a non-KB-aligned custom budget the `read_file` window note floors
/// to whole KB (60_000 → "58KB") while the `read` primitive's footers print
/// the exact "58.6KB". Runs at the default budget would pass even if these
/// values were re-hardcoded, so this test is what keeps the dynamic
/// reporting honest. The workshop slot is a process global; the guard holds
/// the install serially against sibling installers and no assertion runs
/// before the slot is restored, so neither a concurrent plain-`cargo test`
/// run nor a panic here can poison sibling tests (CI's nextest isolates
/// per process anyway).
#[tokio::test]
async fn budget_limited_reads_report_the_effective_configured_budget() {
    let _guard = crate::tools::large_output_router::active_workshop_test_guard();
    let temporary = tempfile::tempdir().expect("tempdir");
    let many_lines: String = (0..200).map(|_| format!("{}\n", "x".repeat(500))).collect();
    std::fs::write(temporary.path().join("many.txt"), many_lines).expect("fixture");
    std::fs::write(temporary.path().join("wide.txt"), "y".repeat(60_001)).expect("fixture");
    let windowed: String = (1..=200)
        .map(|_| format!("{}\n", "z".repeat(400)))
        .collect();
    std::fs::write(temporary.path().join("windowed.txt"), windowed).expect("fixture");
    let context = ToolContext::new(temporary.path());

    crate::tools::large_output_router::WorkshopConfig::install_active(Some(
        &crate::tools::large_output_router::WorkshopConfig {
            read_result_max_bytes: Some(60_000),
            ..crate::tools::large_output_router::WorkshopConfig::default()
        },
    ));
    // Collect results without asserting so the restore below runs even when
    // a read fails; the expects move behind the restore.
    let (ranged, wide, windowed) = async {
        let ranged =
            ReadFileTool::execute_contract_read(json!({"path": "many.txt"}), &context).await;
        let wide = ReadFileTool::execute_contract_read(json!({"path": "wide.txt"}), &context).await;
        let windowed = ReadFileTool
            .execute(json!({"path": "windowed.txt"}), &context)
            .await;
        (ranged, wide, windowed)
    }
    .await;
    crate::tools::large_output_router::WorkshopConfig::install_active(None);
    let ranged = ranged.expect("primitive read result");
    let wide = wide.expect("primitive read result");
    let windowed = windowed.expect("read_file window result");

    assert!(
        ranged.content.contains("(58.6KB limit)"),
        "{}",
        ranged.content
    );
    assert!(
        wide.content
            .contains("Line 1 is 58.6KB, exceeds 58.6KB limit"),
        "{}",
        wide.content
    );
    assert!(wide.content.contains("head -c 60000"), "{}", wide.content);
    assert!(
        windowed.content.contains("exceeded the 58KB read window"),
        "{}",
        windowed.content
    );
}

/// The `read` primitive self-bounds its output to an explicit byte budget and
/// ends budget-limited results with a resume footer. The context compactor's
/// 12K hard limit used to re-truncate those already-bounded results,
/// destroying the continuation contract; the declared `read_budget_bytes`
/// metadata is what exempts them. The legacy `read_file` reader carries the
/// same exemption (see `read_file_budget_truncated_result_declares_its_budget_
/// and_survives_the_compactor` in `file/tests/tools.rs`).
#[tokio::test]
async fn contract_read_result_declares_its_budget_and_survives_the_compactor() {
    let temporary = tempfile::tempdir().expect("tempdir");
    // 999-byte lines: 51 of them plus their separators fit the 50KiB budget
    // (50,999 bytes), line 52 would not. The footer rides on top of the
    // budget-bounded window.
    let line = "z".repeat(999);
    let content = std::iter::repeat_n(line.as_str(), 200)
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(temporary.path().join("big.txt"), &content).expect("fixture");
    let context = ToolContext::new(temporary.path());

    let result = ReadFileTool::execute_contract_read(json!({"path": "big.txt"}), &context)
        .await
        .expect("budgeted read");
    assert!(
        result.content.contains("Use offset=52 to continue"),
        "{}",
        result.content
    );
    assert!(result.content.len() > 12_000);
    let budget = result
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("read_budget_bytes"))
        .and_then(serde_json::Value::as_u64)
        .expect("read_budget_bytes metadata on a budget-limited read");
    assert!(result.content.len() as u64 <= budget);

    // End to end: the compactor passes the budgeted read through untouched.
    let compacted =
        crate::core::engine::compact_tool_result_for_context("deepseek-v3.2-128k", "read", &result);
    assert_eq!(compacted, result.content);
}

#[tokio::test]
async fn contract_read_offset_oob_and_limit_continuation_match_contract() {
    let temporary = tempfile::tempdir().expect("tempdir");
    std::fs::write(temporary.path().join("lines.txt"), "one\ntwo\nthree").expect("fixture");
    let context = ToolContext::new(temporary.path());

    let limited = ReadFileTool::execute_contract_read(
        json!({"path": "lines.txt", "offset": 2, "limit": 1}),
        &context,
    )
    .await
    .expect("limited read");
    assert_eq!(
        limited.content,
        "two\n\n[1 more lines in file. Use offset=3 to continue.]"
    );

    let error =
        ReadFileTool::execute_contract_read(json!({"path": "lines.txt", "offset": 4}), &context)
            .await
            .expect_err("offset beyond EOF");
    assert_eq!(
        error.to_string(),
        "Failed to execute tool: Offset 4 is beyond end of file (3 lines total)"
    );
}

#[tokio::test]
async fn contract_read_uses_magic_not_extension_for_images() {
    let temporary = tempfile::tempdir().expect("tempdir");
    std::fs::write(temporary.path().join("plain.png"), "ordinary text").expect("text fixture");
    std::fs::write(
        temporary.path().join("renamed.data"),
        [b"\x89PNG\r\n\x1a\n".as_slice(), b"\0\0\0\rIHDR".as_slice()].concat(),
    )
    .expect("image fixture");
    let context = ToolContext::new(temporary.path());

    let text = ReadFileTool::execute_contract_read(json!({"path": "plain.png"}), &context)
        .await
        .expect("fake extension remains text");
    assert_eq!(text.content, "ordinary text");
    let image = ReadFileTool::execute_contract_read(json!({"path": "renamed.data"}), &context)
        .await
        .expect("real image uses typed transport");
    assert_eq!(image.content_blocks.len(), 1);
    assert!(matches!(
        &image.content_blocks[0],
        codewhale_tools::ToolResultContentBlock::Image { mime_type, .. }
            if mime_type == "image/png"
    ));
}

#[test]
fn contract_edit_preparation_accepts_string_and_legacy_recovery_forms() {
    let encoded = prepare_contract_edit_input(json!({
        "path": "doc.txt",
        "edits": "[{\"oldText\":\"a\",\"newText\":\"b\"}]"
    }))
    .expect("encoded edits");
    assert_eq!(encoded["edits"][0], json!({"oldText": "a", "newText": "b"}));

    let recovered = prepare_contract_edit_input(json!({
        "path": "doc.txt",
        "edits": {"malformed": true},
        "oldText": "a",
        "newText": "b"
    }))
    .expect("legacy recovery");
    assert_eq!(
        recovered["edits"],
        json!([{"oldText": "a", "newText": "b"}])
    );
    assert!(recovered.get("oldText").is_none());
    assert!(recovered.get("newText").is_none());
}

#[test]
fn contract_edit_fuzzy_normalization_preserves_untouched_lines() {
    let original = "untouched line  \nShe said “hello”—today.   \ntail  \n";
    let updated = apply_contract_edits(
        original,
        &[ContractEdit {
            index: 0,
            old_text: "She said \"hello\"-today.".to_string(),
            new_text: "She said hello.".to_string(),
        }],
        "doc.txt",
    )
    .expect("fuzzy edit");
    assert_eq!(updated, "untouched line  \nShe said hello.\ntail  \n");
}

#[test]
fn contract_edit_fuzzy_maps_unicode_spaces() {
    // Round-2 review pin: the fallback folds NFKC-compatible forms anywhere
    // in oldText, exactly as the `edit` description discloses. The Unicode
    // spaces the description names are delivered by the NFKC pass (NBSP and
    // EN SPACE each fold to a single ASCII space; the em-space family folds
    // to a run), so the pin exercises the observable fold for both
    // representative members rather than the belt-and-braces mapping arm
    // behind NFKC.
    let updated = apply_contract_edits(
        "alpha beta\n",
        &[ContractEdit {
            index: 0,
            old_text: "alpha\u{00A0}beta".to_string(),
            new_text: "alpha gamma".to_string(),
        }],
        "doc.txt",
    )
    .expect("NBSP fold matches");
    assert_eq!(updated, "alpha gamma\n");
    let updated = apply_contract_edits(
        "alpha beta\n",
        &[ContractEdit {
            index: 0,
            old_text: "alpha\u{2002}beta".to_string(),
            new_text: "alpha gamma".to_string(),
        }],
        "doc.txt",
    )
    .expect("en-space fold matches");
    assert_eq!(updated, "alpha gamma\n");
}

#[test]
fn contract_edit_fuzzy_still_requires_leading_indentation() {
    // Round-2 review pin: the negative half of the disclosure — leading
    // indentation is not normalized, so an oldText indented differently from
    // the file (over-indented: a shallower oldText is a plain substring of a
    // deeper-indented line) must miss, and the miss error must restate the
    // normalization set.
    let error = apply_contract_edits(
        "fn main() {\n    ready()\n}\n",
        &[ContractEdit {
            index: 0,
            old_text: "      ready()".to_string(),
            new_text: "      ready()?;".to_string(),
        }],
        "doc.txt",
    )
    .expect_err("indentation drift must not fuzzy-match");
    let message = error.to_string();
    assert!(
        message.contains("normalized automatically"),
        "miss error must restate the normalization set: {message}"
    );
    assert!(
        message.contains("NFKC"),
        "miss error must disclose the same normalization set as the description: {message}"
    );
}

#[tokio::test]
async fn contract_edit_preserves_bom_and_crlf_without_prior_read() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let path = temporary.path().join("doc.txt");
    std::fs::write(&path, "\u{FEFF}alpha\r\nbeta\r\n").expect("fixture");
    let context = ToolContext::new(temporary.path());
    let result = EditFileTool::execute_contract_edits(
        json!({
            "path": "doc.txt",
            "edits": [{"oldText": "alpha\nbeta", "newText": "one\ntwo"}]
        }),
        &context,
    )
    .await
    .expect("edit");
    assert_eq!(
        result.content,
        "Successfully replaced 1 block(s) in doc.txt."
    );
    assert_eq!(
        std::fs::read(&path).expect("updated"),
        "\u{FEFF}one\r\ntwo\r\n".as_bytes()
    );
}

#[tokio::test]
async fn queued_parallel_contract_edits_preserve_both_changes() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let path = temporary.path().join("doc.txt");
    std::fs::write(&path, "alpha\nbeta\ngamma\n").expect("fixture");
    let context = ToolContext::new(temporary.path());
    let first_context = context.clone();
    let second_context = context.clone();

    let first = tokio::spawn(async move {
        EditFileTool::execute_contract_edits(
            json!({"path": "doc.txt", "edits": [{"oldText": "alpha", "newText": "A"}]}),
            &first_context,
        )
        .await
    });
    let second = tokio::spawn(async move {
        EditFileTool::execute_contract_edits(
            json!({"path": "doc.txt", "edits": [{"oldText": "gamma", "newText": "G"}]}),
            &second_context,
        )
        .await
    });
    first.await.expect("first task").expect("first edit");
    second.await.expect("second task").expect("second edit");
    assert_eq!(
        std::fs::read_to_string(path).expect("updated"),
        "A\nbeta\nG\n"
    );
}

#[tokio::test]
async fn cancelled_queued_pi_write_never_starts() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let context = ToolContext::new(temporary.path());
    let path = context.resolve_path("queued.txt").expect("resolved path");
    let held = file_mutation_lock(&path).expect("queue").lock_owned().await;
    let cancellation = CancellationToken::new();
    let queued_context = context.clone().with_cancel_token(cancellation.clone());
    let queued = tokio::spawn(async move {
        WriteFileTool::execute_contract_write(
            json!({"path": "queued.txt", "content": "must-not-land"}),
            &queued_context,
        )
        .await
    });
    tokio::task::yield_now().await;
    cancellation.cancel();
    let error = queued
        .await
        .expect("queued task")
        .expect_err("queued write must cancel");
    assert!(matches!(error, ToolError::Cancelled { .. }));
    assert!(!path.exists());
    drop(held);
}

#[tokio::test]
async fn forkguard_write_primitive_enforces_the_256kib_boundary() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let context = ToolContext::new(temporary.path());
    let at_limit = "x".repeat(WRITE_FILE_MAX_CONTENT_BYTES);
    WriteFileTool::execute_contract_write(
        json!({"path": "at-limit.txt", "content": at_limit}),
        &context,
    )
    .await
    .expect("the exact 256KiB boundary remains writable");
    assert_eq!(
        std::fs::metadata(temporary.path().join("at-limit.txt"))
            .expect("written file")
            .len(),
        WRITE_FILE_MAX_CONTENT_BYTES as u64
    );

    let error = WriteFileTool::execute_contract_write(
        json!({
            "path": "over-limit.txt",
            "content": "x".repeat(WRITE_FILE_MAX_CONTENT_BYTES + 1)
        }),
        &context,
    )
    .await
    .expect_err("a primitive write above 256KiB must fail before touching disk");
    assert!(
        error.to_string().contains("256KB single-call limit"),
        "{error}"
    );
    assert!(!temporary.path().join("over-limit.txt").exists());
}

#[tokio::test]
async fn forkguard_write_file_enforces_the_256kib_boundary() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let context = ToolContext::new(temporary.path());
    let at_limit = "x".repeat(WRITE_FILE_MAX_CONTENT_BYTES);
    WriteFileTool
        .execute(
            json!({"path": "legacy-at-limit.txt", "content": at_limit}),
            &context,
        )
        .await
        .expect("the hidden write_file path accepts exactly 256KiB");
    assert_eq!(
        std::fs::metadata(temporary.path().join("legacy-at-limit.txt"))
            .expect("written file")
            .len(),
        WRITE_FILE_MAX_CONTENT_BYTES as u64
    );

    let error = WriteFileTool
        .execute(
            json!({
                "path": "legacy-over-limit.txt",
                "content": "x".repeat(WRITE_FILE_MAX_CONTENT_BYTES + 1)
            }),
            &context,
        )
        .await
        .expect_err("write_file above 256KiB must fail before touching disk");
    assert!(
        error.to_string().contains("256KB single-call limit"),
        "{error}"
    );
    assert!(!temporary.path().join("legacy-over-limit.txt").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn contract_edit_rejects_read_only_target_before_atomic_replace() {
    use std::os::unix::fs::PermissionsExt;

    let temporary = tempfile::tempdir().expect("tempdir");
    let path = temporary.path().join("readonly.txt");
    std::fs::write(&path, "alpha\n").expect("fixture");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).expect("readonly");
    let context = ToolContext::new(temporary.path());
    let result = EditFileTool::execute_contract_edits(
        json!({"path": "readonly.txt", "edits": [{"oldText": "alpha", "newText": "beta"}]}),
        &context,
    )
    .await;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
        .expect("restore permissions");
    let error = result.expect_err("read-only target must fail");
    assert!(error.to_string().contains("readable and writable"));
    assert_eq!(std::fs::read_to_string(path).expect("unchanged"), "alpha\n");
}
