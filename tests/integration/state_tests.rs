use revera::findings::{Finding, Severity, ValidationStatus};
use revera::report::{LedgerReport, PublicationPlan, RunReport, RunStatus, surfaced_ids};
use revera::state::{FindingState, ReviewState, recheck_transition};

fn finding(file: &str, key: &str, line: u32) -> Finding {
    Finding {
        category: String::new(),
        duplicate_of: None,
        defect_key: key.into(),
        severity: Severity::High,
        file: file.into(),
        start_line: line,
        end_line: None,
        title: "t".into(),
        claim: "c".into(),
        trigger: "".into(),
        impact: "".into(),
        introduced_by_change: true,
        supporting_evidence: vec![],
        counterevidence_checked: vec![],
        validation_status: Some(ValidationStatus::Accepted),
        suggested_fix: None,
        validated_fix: None,
        suggestion: None,
        source: "investigator".into(),
        rationale: None,
        sources: vec![],
    }
}

#[test]
fn state_roundtrip_and_transitions() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = ReviewState::default();
    let f = finding("src/x.rs", "k", 5);
    s.upsert(&f, FindingState::Open);
    s.mark_posted(&[f.id()]);
    s.record_outcome("b", "h", "abc", "key-1", RunStatus::Complete);
    s.save(dir.path()).unwrap();

    let loaded = ReviewState::load(dir.path()).unwrap().unwrap();
    assert_eq!(loaded.findings.len(), 1);
    assert_eq!(loaded.findings[0].status, FindingState::Open);
    assert!(loaded.findings[0].posted);
    assert!(loaded.can_reuse("key-1"));
    assert!(!loaded.can_reuse("key-2"));

    let mut s = loaded;
    s.mark(&f.id(), FindingState::Resolved);
    s.save(dir.path()).unwrap();
    let re = ReviewState::load(dir.path()).unwrap().unwrap();
    assert_eq!(re.findings[0].status, FindingState::Resolved);
    assert!(re.open_findings().is_empty());
}

#[test]
fn upsert_preserves_posted() {
    let mut s = ReviewState::default();
    let f = finding("f.rs", "k", 1);
    s.upsert(&f, FindingState::Open);
    s.mark_posted(&[f.id()]);
    // re-review of the same still-open finding keeps posted=true
    s.upsert(&f, FindingState::Open);
    assert!(s.findings[0].posted);
}

#[test]
fn state_roundtrip_drops_validated_fix() {
    let mut s = ReviewState::default();
    let mut f = finding("f.rs", "k", 1);
    f.validated_fix = Some("verified replacement".into());
    s.upsert(&f, FindingState::Open);

    let back = s.findings[0].to_finding();
    assert_eq!(back.validated_fix, None);
    assert_eq!(back.suggested_fix, None);
}

#[test]
fn state_evidence_preserves_spaced_paths_notes_and_malformed_fallbacks() {
    let mut state = ReviewState::default();
    state.upsert(&finding("src/my file.rs", "spaced", 12), FindingState::Open);
    state.findings[0].evidence = vec![
        "src/my file.rs:12 note with spaces: and:colons".into(),
        "src/my file.rs:12".into(),
        "src/part:12suffix file.rs:34 note:45 remains the note".into(),
        "src/file.rs:not-a-line old fallback note".into(),
        "malformed".into(),
    ];
    let back = state.findings[0].to_finding();
    let evidence: Vec<_> = back
        .supporting_evidence
        .iter()
        .map(|e| (e.path.as_str(), e.start_line, e.note.as_str()))
        .collect();
    assert_eq!(
        evidence,
        vec![
            ("src/my file.rs", 12, "note with spaces: and:colons"),
            ("src/my file.rs", 12, ""),
            ("src/part:12suffix file.rs", 34, "note:45 remains the note"),
            ("src/file.rs", 0, "old fallback note"),
            ("malformed", 0, ""),
        ]
    );
    // Compact references keep one line, so the range is that line.
    assert!(
        back.supporting_evidence
            .iter()
            .all(|e| e.end_line == e.start_line)
    );
}

#[test]
fn recheck_transitions() {
    assert_eq!(
        recheck_transition(ValidationStatus::Rejected),
        FindingState::Resolved
    );
    assert_eq!(
        recheck_transition(ValidationStatus::Accepted),
        FindingState::Open
    );
    assert_eq!(
        recheck_transition(ValidationStatus::Uncertain),
        FindingState::Uncertain
    );
}

#[test]
fn surfaced_ids_only_returns_accepted_findings() {
    let accepted = finding("accepted.rs", "accepted", 1);
    let mut rejected = finding("rejected.rs", "rejected", 2);
    rejected.validation_status = Some(ValidationStatus::Rejected);
    let report = RunReport {
        carried: vec![],
        rechecks: vec![],
        status: RunStatus::Complete,
        reason: None,
        base: "b".into(),
        head: "h".into(),
        strategy: "baseline".into(),
        findings: vec![accepted.clone(), rejected],
        plan: PublicationPlan {
            inline: vec![],
            summary_markdown: String::new(),
            state: ReviewState::default(),
            publish_uncertain: false,
        },
        stats: Default::default(),
        ledger: LedgerReport {
            requests: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            by_route: vec![],
            fallback_events: vec![],
            unavailable_routes: vec![],
            wall_ms: 0,
        },
        publication: Default::default(),
        coverage_gaps: vec![],
        timing: Default::default(),
    };
    assert_eq!(surfaced_ids(&report), vec![accepted.id()]);
}

#[test]
fn state_save_redacts_registered_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let secret = "revera-state-secret-token-987654321";
    revera::redact::register(secret);
    let mut st = ReviewState::default();
    let mut f = finding("a.rs", &format!("leak-{secret}"), 1);
    // Secret straddles the 400-byte clip boundary in claim.
    f.claim = format!("{} {secret} tail", "x".repeat(390));
    st.upsert(&f, FindingState::Open);
    st.save(dir.path()).unwrap();
    let on_disk = std::fs::read_to_string(dir.path().join(".revera/state.json")).unwrap();
    assert!(!on_disk.contains(secret), "{on_disk}");
    assert!(!on_disk.contains("revera-st"), "{on_disk}");
    assert!(on_disk.contains("[REDACTED]"), "{on_disk}");
    let mut reloaded = ReviewState::load(dir.path()).unwrap().unwrap();
    assert_eq!(
        reloaded.findings[0].to_finding().id(),
        reloaded.findings[0].id
    );
    reloaded.mark_posted(&[f.id()]);
    reloaded.upsert(&f, FindingState::Open);
    assert_eq!(reloaded.findings.len(), 1);
    assert!(reloaded.has_posted(&f.id()));
}
