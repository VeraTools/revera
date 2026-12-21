use revera::diff::parse_unified;
use revera::findings::{Finding, Severity, ValidationStatus, collapse, finding_id};
use revera::pipeline::anchor::{Placement, anchor};

fn finding(file: &str, key: &str, line: u32, sev: Severity) -> Finding {
    Finding {
        category: String::new(),
        duplicate_of: None,
        defect_key: key.into(),
        severity: sev,
        file: file.into(),
        start_line: line,
        end_line: None,
        title: format!("title {key}"),
        claim: "claim".into(),
        trigger: "t".into(),
        impact: "i".into(),
        introduced_by_change: true,
        supporting_evidence: vec![],
        counterevidence_checked: vec![],
        validation_status: None,
        suggested_fix: None,
        validated_fix: None,
        suggestion: None,
        source: "investigator".into(),
        rationale: None,
        sources: vec![],
    }
}

#[test]
fn id_is_stable_and_12_hex() {
    let a = finding_id("src/x.rs", "some_defect");
    let b = finding_id("src/x.rs", "some_defect");
    let c = finding_id("src/x.rs", "other_defect");
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert_eq!(a.len(), 12);
    assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn collapse_same_defect_key() {
    let mut a = finding("f.rs", "k1", 10, Severity::Low);
    a.supporting_evidence.push(revera::findings::Evidence {
        path: "f.rs".into(),
        start_line: 10,
        end_line: 10,
        note: "n1".into(),
    });
    let mut b = finding("f.rs", "k1", 40, Severity::High);
    b.title = "different wording entirely".into();
    b.source = "scout:x".into();
    let out = collapse(vec![a, b]);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].severity, Severity::High);
    assert_eq!(out[0].sources.len(), 2);
}

#[test]
fn collapse_overlapping_lines_similar_titles() {
    let mut a = finding("f.rs", "k1", 10, Severity::Medium);
    a.end_line = Some(15);
    a.title = "null pointer dereference in parse".into();
    let mut b = finding("f.rs", "k2", 12, Severity::Low);
    b.title = "parse has null pointer dereference".into();
    let out = collapse(vec![a, b]);
    assert_eq!(out.len(), 1);
}

#[test]
fn repeated_words_do_not_merge_distinct_defects_in_one_scout_order() {
    let mut a = finding("cache.rs", "copy", 10, Severity::Medium);
    a.title = "Cache to cache copy fails".into();
    let mut b = finding("cache.rs", "lock", 10, Severity::High);
    b.title = "Cache lock fails under contention".into();
    assert_eq!(collapse(vec![a.clone(), b.clone()]).len(), 2);
    assert_eq!(collapse(vec![b, a]).len(), 2);
}

#[test]
fn repeating_an_unshared_word_cannot_raise_similarity() {
    let mut a = finding("cache.rs", "lock", 10, Severity::Medium);
    a.title = "Cache update fails with lock contention".into();
    let mut b = finding("cache.rs", "path", 10, Severity::High);
    b.title = "Cache update fails with invalid path path".into();
    assert_eq!(collapse(vec![a, b]).len(), 2);
}

#[test]
fn no_collapse_different_files() {
    let a = finding("a.rs", "k1", 10, Severity::Low);
    let b = finding("b.rs", "k1", 10, Severity::Low);
    assert_eq!(collapse(vec![a, b]).len(), 2);
}

const DIFF: &str = "\
diff --git a/src/x.rs b/src/x.rs
--- a/src/x.rs
+++ b/src/x.rs
@@ -10,3 +10,4 @@
 ctx
-old
+new
+line12
 ctx
";

#[test]
fn anchor_inline_vs_summary() {
    let d = parse_unified(DIFF);
    let mut inside = finding("src/x.rs", "k", 12, Severity::High);
    inside.validation_status = Some(ValidationStatus::Accepted);
    let mut outside = finding("src/x.rs", "k2", 50, Severity::High);
    outside.validation_status = Some(ValidationStatus::Accepted);
    let mut other = finding("other.rs", "k3", 12, Severity::High);
    other.validation_status = Some(ValidationStatus::Accepted);
    let out = anchor(
        &d,
        vec![inside, outside, other],
        10,
        revera::findings::Severity::Low,
    );
    assert_eq!(out[0].placement, Placement::Inline);
    assert_eq!(out[1].placement, Placement::Summary);
    assert_eq!(out[2].placement, Placement::Summary);
}

#[test]
fn anchor_caps_inline() {
    let d = parse_unified(DIFF);
    let mk = |line: u32, sev: Severity, key: &str| {
        let mut f = finding("src/x.rs", key, line, sev);
        f.validation_status = Some(ValidationStatus::Accepted);
        f
    };
    let out = anchor(
        &d,
        vec![mk(12, Severity::Low, "a"), mk(11, Severity::High, "b")],
        1,
        revera::findings::Severity::Low,
    );
    let inline: Vec<_> = out
        .iter()
        .filter(|a| a.placement == Placement::Inline)
        .collect();
    assert_eq!(inline.len(), 1);
    assert_eq!(inline[0].finding.severity, Severity::High);
}

#[test]
fn anchor_lists_findings_below_the_inline_bar_in_the_summary() {
    let d = parse_unified(DIFF);
    let mk = |line: u32, sev: Severity, key: &str| {
        let mut f = finding("src/x.rs", key, line, sev);
        f.validation_status = Some(ValidationStatus::Accepted);
        f
    };
    let out = anchor(
        &d,
        vec![mk(12, Severity::Low, "a"), mk(11, Severity::Medium, "b")],
        1,
        Severity::Medium,
    );
    assert_eq!(out[0].placement, Placement::Summary);
    assert!(out[0].quiet, "low goes quiet");
    assert_eq!(out[1].placement, Placement::Inline, "the cap slot is kept");
    assert!(!out[1].quiet);

    // a low finding outside the diff is quiet too, not "outside the diff"
    let outside = anchor(&d, vec![mk(400, Severity::Low, "c")], 10, Severity::Medium);
    assert_eq!(outside[0].placement, Placement::Summary);
    assert!(outside[0].quiet);

    let all = anchor(&d, vec![mk(12, Severity::Low, "a")], 10, Severity::Low);
    assert_eq!(all[0].placement, Placement::Inline);
    assert!(!all[0].quiet);
}

#[test]
fn summary_lists_lower_severity_findings_once_under_their_own_heading() {
    let mut low = finding("src/x.rs", "a", 12, Severity::Low);
    low.validation_status = Some(ValidationStatus::Accepted);
    low.title = "quiet one".into();
    let mut high = finding("src/x.rs", "b", 11, Severity::High);
    high.validation_status = Some(ValidationStatus::Accepted);
    high.title = "loud one".into();
    let findings = vec![low.clone(), high];
    let lower = vec![&low];
    let s = revera::report::summary_markdown(&revera::report::Summary {
        findings: &findings,
        lower_severity: &lower,
        ..Default::default()
    });
    let head = s
        .find("### Lower-severity findings (not posted inline)")
        .expect("section present");
    assert_eq!(s.matches("quiet one").count(), 1, "{s}");
    assert!(s.find("quiet one").unwrap() > head, "{s}");
    assert!(s.find("loud one").unwrap() < head, "{s}");
}

#[test]
fn anchor_drops_cross_hunk_end_line_and_rejects_old_rename_path() {
    let diff = "\
diff --git a/src/old.rs b/src/new.rs
similarity index 80%
rename from src/old.rs
rename to src/new.rs
--- a/src/old.rs
+++ b/src/new.rs
@@ -1,2 +1,3 @@
 fn a() {}
+fn a2() {}
 fn b() {}
@@ -50,2 +51,3 @@
 fn c() {}
+fn c2() {}
 fn d() {}
";
    let d = parse_unified(diff);
    let mut cross_hunk = finding("src/new.rs", "span", 2, Severity::High);
    cross_hunk.end_line = Some(52);
    let old_name = finding("src/old.rs", "old", 2, Severity::High);
    let out = anchor(&d, vec![cross_hunk, old_name], 10, Severity::Medium);
    assert_eq!(out[0].placement, Placement::Inline);
    assert_eq!(
        out[0].finding.end_line, None,
        "cross-hunk end_line must drop"
    );
    assert_eq!(
        out[1].placement,
        Placement::Summary,
        "old_path cannot anchor inline"
    );
}

#[test]
fn public_text_neutralizes_cr_code_span_breakout_and_quoted_fences() {
    let payload =
        "`x\r\r@everyone [evil](https://evil.example) <a href=\"x\">`\n> ```sh\nrm -rf /\n";
    let out = revera::report::public_text(payload);
    assert!(!out.contains('\r'), "{out:?}");
    assert!(out.contains("@\u{200b}everyone"), "{out:?}");
    assert!(out.contains("&lt;a "), "{out:?}");
    assert!(out.contains("> \\```sh"), "{out:?}");
}

#[test]
fn finding_body_truncation_preserves_fence_balance_and_intact_suggestion() {
    let mut f = finding("src/x.rs", "huge", 12, Severity::High);
    f.validation_status = Some(ValidationStatus::Accepted);
    f.validated_fix = Some("let x = 1;\n".repeat(7_000));
    f.suggestion = Some(revera::findings::Suggestion {
        start_line: 12,
        end_line: 12,
        original: "let x = 1;".into(),
        replacement: "let x = safe_call();".into(),
    });
    let body = revera::report::finding_body(&f);
    assert!(
        body.chars().count() <= 60_000,
        "len={}",
        body.chars().count()
    );
    let marker = format!("\n<!-- revera-id:{} -->", f.id());
    assert!(body.ends_with(&marker));
    // Every opening fence has a matching closing fence so the notice and marker stay outside code.
    let fence_lines = body.lines().filter(|l| l.starts_with("```")).count();
    assert_eq!(fence_lines % 2, 0, "unbalanced fences in:\n{body}");
    assert!(body.contains("```suggestion\nlet x = safe_call();\n```"));
}
