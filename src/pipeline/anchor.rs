use crate::diff::DiffSet;
use crate::findings::{Finding, Severity, ValidationStatus};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placement {
    Inline,
    Summary,
}

#[derive(Debug, Clone)]
pub struct Anchored {
    pub finding: Finding,
    pub placement: Placement,
    /// Below `inline_min_severity`, so listed in the summary's lower-severity
    /// section (whether or not it could have anchored inline).
    pub quiet: bool,
}

/// Anchor accepted findings: inline when the file is in the diff and
/// start_line is a head-side hunk line; else summary. Findings below
/// `inline_min` go to the summary; the rest are capped at `max_findings`,
/// ordered by severity then file/line.
pub fn anchor(
    diff: &DiffSet,
    findings: Vec<Finding>,
    max_findings: usize,
    inline_min: Severity,
) -> Vec<Anchored> {
    let mut items: Vec<Anchored> = findings
        .into_iter()
        .map(|f| {
            let mut f = f;
            // GitHub RIGHT-side inline comments require the current head path
            // (`file.new_path == f.file`) and a single containing hunk.
            let head_file = diff.file(&f.file).filter(|df| df.new_path == f.file);
            let hunk_for_start = head_file.and_then(|df| {
                df.hunks.iter().find(|h| {
                    h.lines.iter().any(|l| {
                        l.new_no == Some(f.start_line)
                            && matches!(
                                l.kind,
                                crate::diff::DiffLineKind::Add | crate::diff::DiffLineKind::Ctx
                            )
                    })
                })
            });
            // Drop an invalid end_line: it must be >= start_line and reside in
            // the exact same head-side diff hunk as start_line; otherwise a bad
            // multi-hunk range becomes a single-line comment.
            if let Some(end) = f.end_line {
                let ok = end >= f.start_line
                    && hunk_for_start.is_some_and(|h| {
                        h.lines.iter().any(|l| {
                            l.new_no == Some(end)
                                && matches!(
                                    l.kind,
                                    crate::diff::DiffLineKind::Add | crate::diff::DiffLineKind::Ctx
                                )
                        })
                    });
                if !ok {
                    f.end_line = None;
                }
            }
            let inline_ok = hunk_for_start.is_some();
            Anchored {
                finding: f,
                placement: if inline_ok {
                    Placement::Inline
                } else {
                    Placement::Summary
                },
                quiet: false,
            }
        })
        .collect();
    // below the inline bar: still reported, but in the summary's
    // lower-severity section, whether or not it could have anchored
    for a in items.iter_mut() {
        if a.finding.severity < inline_min {
            a.placement = Placement::Summary;
            a.quiet = true;
        }
    }
    // cap inline: sort eligible by severity desc then file/line, overflow -> summary
    let mut inline_idx: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, a)| a.placement == Placement::Inline)
        .map(|(i, _)| i)
        .collect();
    inline_idx.sort_by(|&a, &b| {
        let fa = &items[a].finding;
        let fb = &items[b].finding;
        fb.severity
            .cmp(&fa.severity)
            .then(fa.file.cmp(&fb.file))
            .then(fa.start_line.cmp(&fb.start_line))
    });
    for (rank, idx) in inline_idx.into_iter().enumerate() {
        if rank >= max_findings {
            items[idx].placement = Placement::Summary;
        }
    }
    items
}

pub fn is_publishable(f: &Finding) -> bool {
    f.validation_status == Some(ValidationStatus::Accepted) && f.duplicate_of.is_none()
}
