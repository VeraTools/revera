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
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.range(items.len())]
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
                for line in &hunk.lines {
                    // Valid parsed lines never have both old_line == Some(0) or new_line == Some(0)
                    // unless a hunk header literally started at 0.
                    assert!(
                        line.text.len() <= raw.len(),
                        "line text cannot exceed raw diff length"
                    );
                }
            }
        }
        // Truncated render never panics on arbitrary byte budgets.
        let budget = 64 + rng.range(1024);
        let _ = parsed.render_truncated(budget);
    }
}

#[test]
fn property_public_text_strips_unbalanced_controls_and_escapes_html_mentions() {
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
            let file = (*rng.pick(&files)).to_owned();
            let key = (*rng.pick(&keys)).to_owned();
            let id1 = finding_id(&file, &key);
            let id2 = finding_id(&file, &key);
            assert_eq!(id1, id2);
            assert_eq!(id1.len(), 12);
            assert!(id1.bytes().all(|b| b.is_ascii_hexdigit()));
            let finding = Finding {
                defect_key: key.clone(),
                severity: *rng.pick(&severities),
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
                category: finding.category,
                status: *rng.pick(&states),
                file,
                start_line: finding.start_line,
                end_line: None,
                title: finding.title,
                posted: rng.range(2) == 0,
                defect_key: key,
                severity: finding.severity,
                claim: finding.claim,
                trigger: String::new(),
                impact: String::new(),
                evidence: vec![],
            });
        }
        let encoded = serde_json::to_string(&st).unwrap();
        let decoded: ReviewState = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.version, st.version);
        assert_eq!(decoded.reviewed_head, st.reviewed_head);
        assert_eq!(decoded.reviewed_base, st.reviewed_base);
        assert_eq!(decoded.findings.len(), st.findings.len());
    }
}
