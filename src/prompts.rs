pub const INVESTIGATOR: &str = include_str!("../prompts/investigator.md");
pub const VALIDATOR: &str = include_str!("../prompts/validator.md");
pub const RECHECK: &str = include_str!("../prompts/recheck.md");
/// Added to `RECHECK` only when `review.replies` is on.
pub const RECHECK_REPLIES: &str = include_str!("../prompts/recheck_replies.md");
pub const LEAD_PLAN: &str = include_str!("../prompts/lead_plan.md");
pub const LEAD_SYNTHESIZE: &str = include_str!("../prompts/lead_synthesize.md");
pub const WORKER: &str = include_str!("../prompts/worker.md");
pub const FOCUS: &str = include_str!("../prompts/focus.md");
pub const DEDUP: &str = include_str!("../prompts/dedup.md");

/// Hash of every prompt text: part of the review identity so edited
/// prompts never reuse a stored result.
pub fn prompt_version() -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for p in [
        INVESTIGATOR,
        VALIDATOR,
        RECHECK,
        RECHECK_REPLIES,
        LEAD_PLAN,
        LEAD_SYNTHESIZE,
        WORKER,
        FOCUS,
        DEDUP,
        crate::guidance::GUIDANCE_PROMPT,
        crate::guidance::SKILLS_PROMPT,
        crate::guidance::NOTES_PROMPT,
    ] {
        h.update(p.as_bytes());
        h.update([0]);
    }
    h.update(crate::playbook::BUILTIN_REVIEWER.as_bytes());
    for (_, text) in crate::playbook::BUILTIN_SKILLS {
        h.update([0]);
        h.update(text.as_bytes());
    }
    hex::encode(&h.finalize()[..8])
}
