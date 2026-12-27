use super::common::{
    PrepareOut, ReviewRequest, clamp_budget, findings_terminal_check, finish, investigator_user,
    parse_findings_checked, parse_not_checked, prepare,
};
use super::make_client;
use crate::agent::run_agent_checked;
use crate::config::{Config, ModelRoute};
use crate::findings::Finding;
use crate::prompts;
use crate::report::RunReport;
use crate::state::ReviewState;
use crate::tools::submit_findings_spec;
use anyhow::Result;
use futures_util::stream::StreamExt;

/// Render the general section or the defect-class focus template.
pub fn focus_addendum(focus: &str) -> Option<String> {
    focus_addendum_for(focus, &crate::playbook::Playbook::builtin()).ok()
}

pub(crate) fn canonical_class(name: &str) -> &str {
    match name.trim() {
        "cross-file" => "contracts",
        "data" => "logic",
        name => name,
    }
}

pub fn validate_focuses(focuses: &[String], playbook: &crate::playbook::Playbook) -> Result<()> {
    if focuses.is_empty() {
        anyhow::bail!("panel.focuses must contain at least one entry");
    }
    for focus in focuses {
        focus_addendum_for(focus, playbook)?;
    }
    Ok(())
}

pub fn focus_addendum_for(focus: &str, playbook: &crate::playbook::Playbook) -> Result<String> {
    let classes: Vec<_> = focus.split(',').map(canonical_class).collect();
    if focus != "general" {
        for name in &classes {
            if playbook.skill(name).is_none() {
                anyhow::bail!(
                    "unknown panel focus {name:?}; valid names: general, {} (legacy aliases: cross-file, data)",
                    playbook.names().join(", ")
                );
            }
        }
    }
    let section = if focus == "general" {
        "general"
    } else {
        "classes"
    };
    let mut in_section = false;
    let mut out = String::new();
    for line in prompts::FOCUS.lines() {
        if let Some(name) = line.strip_prefix("## ") {
            in_section = name.trim() == section;
            continue;
        }
        if in_section {
            out.push_str(line);
            out.push('\n');
        }
    }
    let out = out.trim();
    if out.is_empty() {
        anyhow::bail!("missing focus template {section}")
    } else {
        Ok(crate::redact::text(&out.replace("{classes}", &classes.join(", "))).into_owned())
    }
}

/// Build (focus, route) lane pairs: one scout repeated per focus when only one
/// scout route is configured; otherwise focuses.len() must == scouts.len().
pub fn scout_lanes(
    scouts: &[ModelRoute],
    focuses: &[String],
    default_route: &ModelRoute,
) -> Result<Vec<(String, ModelRoute)>> {
    if scouts.is_empty() {
        return Ok(focuses
            .iter()
            .map(|f| (f.clone(), default_route.clone()))
            .collect());
    }
    if scouts.len() == 1 {
        return Ok(focuses
            .iter()
            .map(|f| (f.clone(), scouts[0].clone()))
            .collect());
    }
    crate::config::check_lane_cardinality(focuses.len(), scouts.len())?;
    Ok(focuses
        .iter()
        .cloned()
        .zip(scouts.iter().cloned())
        .collect())
}

/// Panel strategy: concurrent scout lanes (investigator prompt + focus
/// addendum), union of all findings, collapse, shared validate+finish.
pub async fn run(cfg: &Config, req: &ReviewRequest) -> Result<(RunReport, ReviewState)> {
    let mut prep = match prepare(cfg, req, "panel").await? {
        PrepareOut::Ready(p) => p,
        PrepareOut::ShortCircuit(rep, st) => return Ok((*rep, st)),
    };

    let scouts: Vec<ModelRoute> = cfg
        .models
        .scouts
        .as_ref()
        .map(|s| s.iter().map(|sc| sc.route.clone()).collect())
        .unwrap_or_default();
    let lanes = scout_lanes(&scouts, &cfg.panel.focuses, &cfg.models.investigator)?;
    let n_scouts = lanes.len();

    let terminal = submit_findings_spec(&cfg.playbook);
    let user: std::sync::Arc<str> = std::sync::Arc::from(
        investigator_user(req, &prep.diff, cfg.review.max_diff_bytes)
            + &prep.guidance.prompt_block()
            + &prep.tracked_block(cfg.review.validate),
    );
    let fingerprint = serde_json::to_string(&cfg.review_fingerprint("panel"))
        .expect("serializing a JSON value cannot fail");
    let max_req = cfg.budget.run_max_requests;
    let ledger0 = prep.ledger.clone();
    let tb0 = prep.toolbox.clone();
    let timing0 = prep.timing.clone();
    let wall = prep.wall;
    let investigation_deadline = prep.investigation_deadline();
    let lane_futs = lanes
        .iter()
        .enumerate()
        .map(|(lane_index, (focus, route))| {
            let ledger = ledger0.clone();
            let tb = tb0.clone();
            let user = user.clone();
            let terminal = terminal.clone();
            let focus = focus.clone();
            let route = route.clone();
            let retries = cfg.budget.retries;
            let timing = timing0.clone();
            let key = super::cache_key_from_fingerprint(&fingerprint, &focus, None);
            async move {
                let lane_start = std::time::Instant::now();
                if ledger.request_count() >= max_req || lane_start >= investigation_deadline {
                    timing.record(
                        "lane",
                        &format!("panel:{focus}"),
                        lane_start,
                        wall,
                        "skipped",
                    );
                    return (lane_index, focus, None, lane_start);
                }
                let budget = clamp_budget(
                    cfg.scout_tool_calls(),
                    cfg.budget.agent_max_seconds,
                    investigation_deadline,
                );
                let client = match make_client(
                    &route,
                    &focus,
                    Some(key),
                    ledger,
                    max_req,
                    retries,
                    &terminal.name,
                ) {
                    Ok(c) => c,
                    Err(e) => return (lane_index, focus, Some(Ok(Err(e))), lane_start),
                };
                let addendum =
                    focus_addendum_for(&focus, &cfg.playbook).expect("validated before prepare");
                let system = format!(
                    "{}{}\n\n# Focus: {}\n\n{}",
                    prompts::INVESTIGATOR,
                    cfg.playbook.investigator_block(),
                    focus,
                    addendum
                );
                // Even the agent's terminal grace must leave validation time intact.
                let run = tokio::time::timeout_at(
                    investigation_deadline.into(),
                    run_agent_checked(
                        client.as_ref(),
                        &system,
                        &[&user],
                        &tb,
                        &terminal,
                        &budget,
                        &findings_terminal_check,
                    ),
                )
                .await;
                (lane_index, focus, Some(run), lane_start)
            }
        });
    let mut stream =
        futures_util::stream::iter(lane_futs).buffer_unordered(cfg.review.concurrency.max(1));
    let mut completed: Vec<CompletedScout> = vec![];
    let mut skipped = 0usize;
    while let Some((lane_index, focus, run, lane_start)) = stream.next().await {
        let Some(run) = run else {
            skipped += 1;
            continue;
        };
        let mut lane_findings: Vec<Finding> = vec![];
        let mut lane_partials: Vec<String> = vec![];
        let mut lane_gaps: Vec<String> = vec![];
        let outcome = match run {
            Ok(Ok(r)) => match r.stopped {
                crate::agent::StopReason::Terminal => {
                    prep.stats.repaired |= r.repaired;
                    if let Some(call) = &r.final_call {
                        let unchecked = parse_not_checked(&call.arguments);
                        if !unchecked.is_empty() {
                            lane_partials.push(format!(
                                "scout {focus} reported {} unchecked area(s)",
                                unchecked.len()
                            ));
                            lane_gaps.extend(unchecked);
                        }
                        let parsed = parse_findings_checked(&call.arguments);
                        prep.stats.malformed_findings += parsed.dropped;
                        let mut fs = parsed.findings;
                        let n = fs.len();
                        for f in &mut fs {
                            f.source = format!("panel:{focus}");
                            f.sources = vec![f.source.clone()];
                        }
                        lane_findings = fs;
                        match parsed.problem {
                            Some(p) => {
                                lane_partials
                                    .push(format!("scout {focus} submission incomplete: {p}"));
                                "ok:malformed".to_string()
                            }
                            None if n > 0 => "ok:candidates".to_string(),
                            None => "ok".to_string(),
                        }
                    } else {
                        lane_partials.push(format!("scout {focus} ended without a submission"));
                        "error".to_string()
                    }
                }
                crate::agent::StopReason::TimeBudget => {
                    lane_partials.push(format!("scout {focus} stopped early: TimeBudget"));
                    "timeout".into()
                }
                crate::agent::StopReason::ToolBudget => {
                    lane_partials.push(format!("scout {focus} stopped early: ToolBudget"));
                    "tool_budget".into()
                }
                other => {
                    lane_partials.push(format!("scout {focus} stopped early: {other}"));
                    "error".into()
                }
            },
            Ok(Err(e)) => {
                lane_partials.push(format!("scout {focus} failed: {e}"));
                format!("error:{}", crate::text::excerpt_bytes(&e.to_string(), 60))
            }
            Err(_) => {
                lane_partials.push(format!("scout {focus} reached investigation deadline"));
                "timeout".into()
            }
        };
        prep.timing.record(
            "lane",
            &format!("panel:{focus}"),
            lane_start,
            prep.wall,
            &outcome,
        );
        completed.push(CompletedScout {
            lane_index,
            findings: lane_findings,
            partial_reasons: lane_partials,
            coverage_gaps: lane_gaps,
        });
    }
    let (raw, partial_reasons, coverage_gaps) = merge_lanes(completed);
    prep.partial_reasons.extend(partial_reasons);
    prep.coverage_gaps.extend(coverage_gaps);
    if skipped > 0 {
        prep.partial_reasons.push(format!(
            "investigation deadline or run budget exhausted before {skipped} lanes"
        ));
    }
    let n_raw = raw.len();
    let unique = crate::findings::collapse(raw);
    let n_unique = unique.len();
    prep.report_note = Some(format!(
        "panel: {n_scouts} scouts, {n_raw} raw candidates → {n_unique} unique"
    ));
    prep.coverage = format!(
        "{n_scouts} scout lanes ({}); unioned and merged",
        cfg.panel.focuses.join(", ")
    );

    let labels: Vec<String> = lanes.iter().map(|(f, _)| format!("scout:{f}")).collect();
    finish(cfg, prep, unique, &labels).await
}

struct CompletedScout {
    lane_index: usize,
    findings: Vec<Finding>,
    partial_reasons: Vec<String>,
    coverage_gaps: Vec<String>,
}

/// Concatenate lane results in configured lane order, so `Finding::id()`
/// collapsing and report ordering do not depend on async completion races.
fn merge_lanes(mut completed: Vec<CompletedScout>) -> (Vec<Finding>, Vec<String>, Vec<String>) {
    completed.sort_by_key(|c| c.lane_index);
    let (mut findings, mut partials, mut gaps) = (vec![], vec![], vec![]);
    for c in completed {
        findings.extend(c.findings);
        partials.extend(c.partial_reasons);
        gaps.extend(c.coverage_gaps);
    }
    (findings, partials, gaps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ModelRoute, Protocol};
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn route(model: &str) -> ModelRoute {
        ModelRoute {
            protocol: Protocol::OpenaiChat,
            base_url: Some("http://127.0.0.1:1".into()),
            api_key_env: Some("REVERA_TEST_KEY".into()),
            model: model.into(),
            max_output_tokens: 100,
            timeout_secs: 300,
            cache: false,
            temperature: 0.0,
            extra_headers: HashMap::new(),
            session_header: None,
            script: None,
            reasoning: crate::config::Reasoning::default(),
            fallback: vec![],
        }
    }

    #[test]
    fn focus_addendum_parses_sections() {
        let g = focus_addendum("general").expect("general section");
        assert!(!g.is_empty());
        let c = focus_addendum("cross-file").expect("cross-file section");
        assert_ne!(g, c);
        assert!(focus_addendum("nonexistent-focus").is_none());
    }

    #[test]
    fn scout_lanes_rules() {
        let focuses = vec!["general".to_string(), "cross-file".to_string()];
        // empty -> repeat default per focus
        let lanes = scout_lanes(&[], &focuses, &route("inv")).unwrap();
        assert_eq!(lanes.len(), 2);
        assert!(lanes.iter().all(|(_, r)| r.model == "inv"));
        // single scout -> repeated
        let lanes = scout_lanes(&[route("s0")], &focuses, &route("inv")).unwrap();
        assert_eq!(lanes.len(), 2);
        assert!(lanes.iter().all(|(_, r)| r.model == "s0"));
        // equal counts -> zipped
        let lanes = scout_lanes(&[route("a"), route("b")], &focuses, &route("inv")).unwrap();
        assert_eq!(lanes[0].0, "general");
        assert_eq!(lanes[0].1.model, "a");
        assert_eq!(lanes[1].1.model, "b");
        // mismatch -> error
        assert!(
            scout_lanes(
                &[route("a"), route("b"), route("c")],
                &focuses,
                &route("inv")
            )
            .is_err()
        );
    }

    #[test]
    fn out_of_order_lane_completions_merge_in_lane_order() {
        let lane = |lane_index: usize, key: &str| CompletedScout {
            lane_index,
            findings: vec![
                serde_json::from_value(serde_json::json!({
                    "defect_key": key, "severity": "high", "file": "a.rs", "start_line": 1,
                    "title": key, "claim": "c", "category": "logic"
                }))
                .unwrap(),
            ],
            partial_reasons: vec![format!("partial {lane_index}")],
            coverage_gaps: vec![format!("gap {lane_index}")],
        };
        let (findings, partials, gaps) =
            merge_lanes(vec![lane(2, "c"), lane(0, "a"), lane(1, "b")]);
        let keys: Vec<_> = findings.iter().map(|f| f.defect_key.as_str()).collect();
        assert_eq!(keys, ["a", "b", "c"]);
        assert_eq!(partials, ["partial 0", "partial 1", "partial 2"]);
        assert_eq!(gaps, ["gap 0", "gap 1", "gap 2"]);
    }

    #[test]
    fn no_std_pathbuf() {
        let _ = PathBuf::new();
    }
}
