//! Compact deterministic randomized property tests for core invariants:
//! unified diff parsing, public comment sanitization, and review state round-trips.

use revera::diff;
use revera::findings::{Finding, Severity, ValidationStatus, finding_id};
use revera::report;
use revera::state::{FindingState, ReviewState, StateFinding};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn range(&mut self, max: usize) -> usize {
        if max == 0 {
            0
        } else {
            (self.next_u64() as usize) % max
        }
    }
    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.range(items.len())]
    }
}

#[test]
fn property_parse_unified_never_panics_and_tracks_line_bounds() {
    let mut rng = Rng::new(0x5EED_D1FF_2026);
    let tokens = [
        "diff --git a/src/a.rs b/src/a.rs",
        "diff --git a/old.rs b/new.rs",
        "rename from old.rs",
        "rename to new.rs",
        "old mode 100644",
        "new mode 100755",
        "Binary files a/bin.dat and b/bin.dat differ",
        "GIT binary patch",
        "--- a/src/a.rs",
        "+++ b/src/a.rs",
        "--- /dev/null",
        "+++ /dev/null",
        "@@ -1,3 +1,4 @@ fn main()",
        "@@ -10,0 +11,2 @@",
        "@@ -malformed +bad @@",
        " context line",
        "+added line",
        "-deleted line",
        "-- double minus",
        "++ double plus",
        "\\ No newline at end of file",
        "",
    ];
    for _ in 0..200 {
        let line_count = 1 + rng.range(40);
        let crlf = rng.range(3) == 0;
        let sep = if crlf { "\r\n" } else { "\n" };
        let mut raw = String::new();
        for _ in 0..line_count {
            raw.push_str(rng.pick(&tokens));
            raw.push_str(sep);
        }
        let parsed = diff::parse_unified(&raw);
        for file in &parsed.files {
            for hunk in &file.hunks {
                let mut exp_old = hunk.old_start;
                let mut exp_new = hunk.new_start;
                for line in &hunk.lines {
                    match line.kind {
                        diff::DiffLineKind::Add => {
                            assert_eq!(line.old_no, None);
                            assert_eq!(line.new_no, Some(exp_new));
                            exp_new += 1;
                        }
                        diff::DiffLineKind::Del => {
                            assert_eq!(line.old_no, Some(exp_old));
                            assert_eq!(line.new_no, None);
                            exp_old += 1;
                        }
                        diff::DiffLineKind::Ctx => {
                            assert_eq!(line.old_no, Some(exp_old));
                            assert_eq!(line.new_no, Some(exp_new));
                            exp_old += 1;
                            exp_new += 1;
                        }
                    }
                }
            }
        }
        // Truncated render never panics on arbitrary byte budgets.
        let budget = 64 + rng.range(1024);
        let _ = parsed.render_truncated(budget);
    }

    // Structured valid hunks: verify exact header parsing, line numbering, and head_side_lines.
    for _ in 0..100 {
        let old_start = (1 + rng.range(50)) as u32;
        let new_start = (1 + rng.range(50)) as u32;
        let count = 1 + rng.range(20);
        let mut body = String::new();
        let mut old_len = 0u32;
        let mut new_len = 0u32;
        let mut expected = Vec::new();
        let mut expected_head_lines = std::collections::BTreeSet::new();
        for i in 0..count {
            let kind = rng.pick(&[
                diff::DiffLineKind::Add,
                diff::DiffLineKind::Del,
                diff::DiffLineKind::Ctx,
            ]);
            let text = format!("line_{i}");
            match kind {
                diff::DiffLineKind::Add => {
                    body.push('+');
                    let n = new_start + new_len;
                    expected.push((kind, None, Some(n), text.clone()));
                    expected_head_lines.insert(n);
                    new_len += 1;
                }
                diff::DiffLineKind::Del => {
                    body.push('-');
                    let o = old_start + old_len;
                    expected.push((kind, Some(o), None, text.clone()));
                    old_len += 1;
                }
                diff::DiffLineKind::Ctx => {
                    body.push(' ');
                    let o = old_start + old_len;
                    let n = new_start + new_len;
                    expected.push((kind, Some(o), Some(n), text.clone()));
                    expected_head_lines.insert(n);
                    old_len += 1;
                    new_len += 1;
                }
            }
            body.push_str(&text);
            body.push('\n');
        }
        let raw = format!(
            "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -{old_start},{old_len} +{new_start},{new_len} @@\n{body}"
        );
        let parsed = diff::parse_unified(&raw);
        assert_eq!(parsed.files.len(), 1);
        assert_eq!(parsed.files[0].hunks.len(), 1);
        let hunk = &parsed.files[0].hunks[0];
        assert_eq!(
            (hunk.old_start, hunk.old_len, hunk.new_start, hunk.new_len),
            (old_start, old_len, new_start, new_len)
        );
        let got: Vec<_> = hunk
            .lines
            .iter()
            .map(|l| (l.kind, l.old_no, l.new_no, l.text.clone()))
            .collect();
        assert_eq!(got, expected);
        assert_eq!(parsed.head_side_lines("src/a.rs"), expected_head_lines);
    }
}

/// `public_text` neutralizes raw HTML and comments for any mix of fragments,
/// including bidi controls (which it passes through; suggestion bodies are
/// screened separately by `checked_suggestion`).
#[test]
fn property_public_text_neutralizes_html_and_comments_for_mixed_input() {
    let mut rng = Rng::new(0x5EED_9B1C_2026);
    let fragments = [
        "plain text",
        "<script>alert(1)</script>",
        "<img src=x onerror=alert(1)>",
        "@alice",
        "@org/team",
        "```rust\nlet x = @bob;\n```",
        "inline `code <tag> @carol`",
        "line1\rline2\r\nline3",
        "<!-- hidden -->",
        "> quoted text",
        "https://example.com/a?b=1",
        "\u{202E}bidi\u{2066}override",
    ];
    for _ in 0..200 {
        let count = 1 + rng.range(12);
        let mut input = String::new();
        for _ in 0..count {
            input.push_str(rng.pick(&fragments));
            input.push_str(if rng.range(2) == 0 { "\n" } else { " " });
        }
        let sanitized = report::public_text(&input);
        assert!(
            !sanitized.contains("<script>"),
            "raw <script> leaked: {sanitized:?}"
        );
        assert!(
            !sanitized.contains("<!--"),
            "raw HTML comment leaked: {sanitized:?}"
        );
        // Never panics on re-application (idempotent safety check).
        let _ = report::public_text(&sanitized);
    }
}

#[test]
fn property_review_state_round_trip_and_finding_id_determinism() {
    let mut rng = Rng::new(0x5EED_57A7_2026);
    let files = ["src/a.rs", "src/sub/b.ts", "pkg/c.py", "README.md"];
    let keys = ["null-deref", "race-lock", "off-by-one", "auth-bypass"];
    let severities = [Severity::High, Severity::Medium, Severity::Low];
    let states = [
        FindingState::Open,
        FindingState::Resolved,
        FindingState::Uncertain,
        FindingState::Rejected,
    ];
    for _ in 0..100 {
        let mut st = ReviewState {
            version: revera::state::STATE_VERSION,
            reviewed_head: format!("{:040x}", rng.next_u64()),
            reviewed_base: format!("{:040x}", rng.next_u64()),
            ..ReviewState::default()
        };
        let n = rng.range(12);
        for _ in 0..n {
            let file = rng.pick(&files).to_owned();
            let key = rng.pick(&keys).to_owned();
            let id1 = finding_id(&file, &key);
            let id2 = finding_id(&file, &key);
            assert_eq!(id1, id2);
            assert_eq!(id1.len(), 12);
            assert!(id1.bytes().all(|b| b.is_ascii_hexdigit()));
            let finding = Finding {
                defect_key: key.clone(),
                severity: rng.pick(&severities),
                category: "logic".into(),
                file: file.clone(),
                start_line: (1 + rng.range(500)) as u32,
                end_line: None,
                title: format!("Defect {key}"),
                claim: "Claim".into(),
                trigger: String::new(),
                impact: String::new(),
                introduced_by_change: true,
                supporting_evidence: vec![],
                suggested_fix: None,
                suggestion: None,
                source: "baseline".into(),
                sources: vec![],
                validation_status: Some(ValidationStatus::Accepted),
                validated_fix: None,
                rationale: None,
                counterevidence_checked: vec![],
                duplicate_of: None,
            };
            assert_eq!(finding.id(), id1);
            st.findings.push(StateFinding {
                id: id1,
                withdrawn: None,
                lines_at: None,
                evidence_at: None,
                category: finding.category,
                status: rng.pick(&states),
                file,
                start_line: finding.start_line,
                end_line: if rng.range(2) == 0 {
                    Some(finding.start_line + rng.range(10) as u32)
                } else {
                    None
                },
                title: finding.title,
                posted: rng.range(2) == 0,
                reopened: rng.range(2) == 0,
                defect_key: key,
                severity: finding.severity,
                claim: finding.claim,
                trigger: if rng.range(2) == 0 {
                    "on empty input".into()
                } else {
                    String::new()
                },
                impact: if rng.range(2) == 0 {
                    "panic".into()
                } else {
                    String::new()
                },
                evidence: if rng.range(2) == 0 {
                    vec!["src/a.rs:10".into()]
                } else {
                    vec![]
                },
            });
        }
        let encoded = serde_json::to_string(&st).unwrap();
        let decoded: ReviewState = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.version, st.version);
        assert_eq!(decoded.reviewed_head, st.reviewed_head);
        assert_eq!(decoded.reviewed_base, st.reviewed_base);
        assert_eq!(decoded.findings.len(), st.findings.len());
        assert_eq!(serde_json::to_string(&decoded).unwrap(), encoded);
        for (got, want) in decoded.findings.iter().zip(st.findings.iter()) {
            assert_eq!(got.id, want.id);
            assert_eq!(got.category, want.category);
            assert_eq!(got.status, want.status);
            assert_eq!(got.file, want.file);
            assert_eq!(got.start_line, want.start_line);
            assert_eq!(got.end_line, want.end_line);
            assert_eq!(got.title, want.title);
            assert_eq!(got.posted, want.posted);
            assert_eq!(got.reopened, want.reopened);
            assert_eq!(got.defect_key, want.defect_key);
            assert_eq!(got.severity, want.severity);
            assert_eq!(got.claim, want.claim);
            assert_eq!(got.trigger, want.trigger);
            assert_eq!(got.impact, want.impact);
            assert_eq!(got.evidence, want.evidence);
        }
    }
}
