use super::common::{
    PrepareOut, ReviewRequest, clamp_budget, findings_terminal_check, finish,
    parse_findings_checked, parse_not_checked, prepare,
};
use super::make_client;
use crate::agent::run_agent_checked;
use crate::config::Config;
use crate::findings::{Finding, same_defect};
use crate::prompts;
use crate::report::RunReport;
use crate::state::ReviewState;
use crate::tools::{submit_findings_spec, submit_worker_result_spec, terminal_submit_plan_spec};
use anyhow::Result;
use futures_util::stream::StreamExt;
use serde::Deserialize;

/// Tools a delegated worker may call: read-only inspection plus both
/// retrieval families, so a lexical-only run (Vera disabled or degraded)
/// can still discover untouched files.
pub const WORKER_TOOLS: &[&str] = &[
    "read_file",
    "read_skill",
    "list_changed_files",
    "diff_context",
    "grep_repo",
    "find_files",
    "vera_search",
    "vera_references",
    "vera_grep",
    "vera_overview",
    "web_search",
    "web_read",
];

#[derive(Debug, Clone, Deserialize)]
pub struct PlanQuestion {
    #[serde(default)]
    pub id: String,
    pub question: String,
    #[serde(default)]
    pub symbols: Vec<String>,
    #[serde(default)]
    pub expected_evidence: String,
    #[serde(default)]
    pub stop_condition: String,
    #[serde(default)]
    pub files_hint: Vec<String>,
}

/// One worker's raw result, stored verbatim (bounded) for synthesis.
#[derive(Debug)]
struct WorkerReport {
    question_id: String,
    result: String,
    answer: String,
    raw: String,
    findings: Vec<Finding>,
    gaps: Vec<String>,
}

fn worker_failure_reason(index: usize, model: &str, detail: &str) -> String {
    format!("worker {index} ({model}) did not complete: {detail}")
}

fn plan_question_id(id: &str, index: usize) -> String {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        format!("q{}", index + 1)
    } else {
        trimmed.to_string()
    }
}

fn plan_terminal_check(args: &serde_json::Value) -> Result<(), String> {
    let Some(arr) = args["questions"].as_array() else {
        return Err("submit_plan requires a `questions` array".into());
    };
    let mut bad = 0usize;
    let mut blank = 0usize;
    let mut dup_ids = 0usize;
    let mut seen_ids = std::collections::HashSet::new();
    for (i, q) in arr.iter().enumerate() {
        match serde_json::from_value::<PlanQuestion>(q.clone()) {
            Ok(pq) => {
                if pq.question.trim().is_empty() {
                    blank += 1;
                    continue;
                }
                let qid = plan_question_id(&pq.id, i);
                if !seen_ids.insert(qid) {
                    dup_ids += 1;
                }
            }
            Err(_) => bad += 1,
        }
    }
    let mut problems = Vec::new();
    if bad > 0 {
        problems.push(format!(
            "{bad} of {} plan question(s) are malformed; each must include a string `question`",
            arr.len()
        ));
    }
    if blank > 0 {
        problems.push(format!(
            "{blank} of {} plan question(s) have a blank `question`",
            arr.len()
        ));
    }
    if dup_ids > 0 {
        problems.push(format!("{dup_ids} plan question(s) reuse a duplicate `id`"));
    }
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }
    Ok(())
}

// Only delegated plans and worker reports can be parsed item by item. Keep
// their first submission if the repair request never returns another one.
async fn run_delegated_lane(
    client: &dyn crate::provider::ModelClient,
    system: &str,
    user: &str,
    tools: &dyn crate::agent::AgentTools,
    terminal: &crate::provider::ToolSpec,
    budget: &crate::agent::AgentBudget,
    check: crate::agent::TerminalCheck<'_>,
) -> Result<crate::agent::AgentRun, crate::provider::ProviderError> {
    let original = std::sync::OnceLock::new();
    let mut run = run_agent_checked(client, system, &[user], tools, terminal, budget, &|args| {
        check(args).inspect_err(|_| {
            original.get_or_init(|| args.clone());
        })
    })
    .await?;
    if run.final_call.is_none()
        && let Some(arguments) = original.into_inner()
    {
        run.final_call = Some(crate::provider::ToolCall {
            id: String::new(),
            name: terminal.name.clone(),
            arguments,
        });
    }
    Ok(run)
}

/// Bytes of one worker's parsed findings shown to the lead.
const SHOWN_FINDINGS_BYTES: usize = 6000;

/// Keep the first `max` questions; the reason to report when some are left out.
fn cap_questions(questions: &mut Vec<PlanQuestion>, max: usize) -> Option<String> {
    let planned = questions.len();
    questions.truncate(max);
    (planned > max)
        .then(|| format!("lead planned {planned} questions; only the first {max} were kept"))
}

/// The leading findings that fit whole into the lead's view of one worker, as
/// JSON, and how many those are.
fn shown_findings(findings: &[Finding]) -> (String, usize) {
    let mut text = String::from("[]");
    for shown in 1..=findings.len() {
        let next = serde_json::to_string_pretty(&findings[..shown]).unwrap_or_default();
        if next.len() > SHOWN_FINDINGS_BYTES {
            return (text, shown - 1);
        }
        text = next;
    }
    (text, findings.len())
}

/// Whether the arguments are only the adapter's wrapper around text it could
/// not parse.
fn unparsed(args: &serde_json::Value) -> bool {
    args.as_object()
        .is_some_and(|o| o.len() == 1 && o.contains_key("_raw"))
}

fn worker_terminal_check(args: &serde_json::Value) -> Result<(), String> {
    if unparsed(args) {
        return Err(
            "the arguments were not valid JSON, perhaps cut off; submit a shorter report".into(),
        );
    }
    if let Some(cf) = args.get("candidate_findings")
        && !cf.is_null()
    {
        let parsed = parse_findings_checked(&serde_json::json!({"findings": cf}));
        if let Some(p) = parsed.problem {
            return Err(format!("invalid `candidate_findings`: {p}"));
        }
    }
    Ok(())
}

/// Delegated strategy: lead plans bounded questions, workers answer them
/// concurrently, the lead synthesizes final candidates.
pub async fn run(cfg: &Config, req: &ReviewRequest) -> Result<(RunReport, ReviewState)> {
    let mut prep = match prepare(cfg, req, "delegated").await? {
        PrepareOut::Ready(p) => p,
        PrepareOut::ShortCircuit(rep, st) => return Ok((*rep, st)),
    };
    let labels = vec![
        "lead".to_string(),
        "workers".to_string(),
        "validator".to_string(),
    ];
    let candidates = delegated_candidates(cfg, req, &mut prep).await?;
    finish(cfg, prep, candidates, &labels).await
}

async fn delegated_candidates(
    cfg: &Config,
    req: &ReviewRequest,
    prep: &mut super::common::Prepared,
) -> Result<Vec<Finding>> {
    let lead_route = cfg
        .models
        .lead
        .clone()
        .unwrap_or_else(|| cfg.models.investigator.clone());

    // Render the bounded diff once and reuse across planner, workers, and synthesis.
    let diff_text = prep.diff.render_truncated(cfg.review.max_diff_bytes);
    let fingerprint = serde_json::to_string(&cfg.review_fingerprint("delegated"))
        .expect("serializing a JSON value cannot fail");
    let investigation_deadline = prep.investigation_deadline();

    // ---- 1. lead plans ----
    let plan_terminal = terminal_submit_plan_spec();
    let lead = make_client(
        &lead_route,
        "lead",
        Some(super::cache_key_from_fingerprint(
            &fingerprint,
            "lead",
            None,
        )),
        prep.ledger.clone(),
        cfg.budget.run_max_requests,
        cfg.budget.retries,
        &plan_terminal.name,
    )?;
    let changed: Vec<String> = prep
        .diff
        .files
        .iter()
        .map(|f| format!("{:?} {}", f.status, f.new_path))
        .collect();
    let mut user = format!(
        "PR title: {}\n\nPR body:\n{}\n\nChanged files:\n{}\n\nDiff:\n{}",
        req.title.as_deref().unwrap_or("(untitled)"),
        req.body,
        changed.join("\n"),
        diff_text,
    ) + &prep.guidance.prompt_block()
        + &prep.tracked_block(cfg.review.validate);
    if !prep.rechecks.is_empty() {
        user.push_str("\n\nPrior findings under recheck:\n");
        for r in &prep.rechecks {
            user.push_str(&format!("- {}:{} {}\n", r.file, r.start_line, r.title));
        }
    }
    let system = prompts::LEAD_PLAN
        .replace("{max_questions}", &cfg.delegated.max_questions.to_string())
        + &cfg.playbook.investigator_block();
    let plan_start = std::time::Instant::now();
    let plan_tools = prep.toolbox.without_web();
    let run = match tokio::time::timeout_at(
        investigation_deadline.into(),
        run_delegated_lane(
            lead.as_ref(),
            &system,
            &user,
            &plan_tools,
            &plan_terminal,
            &prep.budget(6, cfg.budget.agent_max_seconds),
            &plan_terminal_check,
        ),
    )
    .await
    {
        Ok(run) => run?,
        Err(_) => {
            prep.timing
                .record("plan", "lead", plan_start, prep.wall, "timeout");
            prep.partial_reasons
                .push("lead planner reached investigation deadline".into());
            return Ok(vec![]);
        }
    };
    prep.stats.repaired |= run.repaired;
    let plan_outcome = match run.stopped {
        crate::agent::StopReason::Terminal => "ok",
        crate::agent::StopReason::TimeBudget => "timeout",
        crate::agent::StopReason::ToolBudget => "tool_budget",
        _ => "error",
    };
    prep.timing
        .record("plan", "lead", plan_start, prep.wall, plan_outcome);
    if run.stopped != crate::agent::StopReason::Terminal {
        prep.partial_reasons
            .push(format!("lead planner stopped early: {}", run.stopped));
    }
    let mut questions: Vec<PlanQuestion> = {
        if let Some(c) = run.final_call.as_ref() {
            if let Some(a) = c.arguments["questions"].as_array() {
                let mut parsed = Vec::with_capacity(a.len());
                let mut seen_ids = std::collections::HashSet::new();
                let mut dropped = 0usize;
                for (i, q) in a.iter().enumerate() {
                    match serde_json::from_value::<PlanQuestion>(q.clone()) {
                        Ok(mut pq) if !pq.question.trim().is_empty() => {
                            let base = plan_question_id(&pq.id, i);
                            let mut qid = base.clone();
                            let mut suffix = 2usize;
                            while !seen_ids.insert(qid.clone()) {
                                qid = format!("{base}-{suffix}");
                                suffix += 1;
                            }
                            pq.id = qid;
                            parsed.push(pq);
                        }
                        _ => dropped += 1,
                    }
                }
                if dropped > 0 {
                    prep.partial_reasons.push(format!(
                        "lead planner dropped {dropped} malformed question(s)"
                    ));
                }
                parsed
            } else {
                prep.partial_reasons
                    .push("lead planner submission had no `questions` array".into());
                vec![]
            }
        } else {
            prep.partial_reasons
                .push("lead planner ended without a submission".into());
            vec![]
        }
    };
    if let Some(reason) = cap_questions(&mut questions, cfg.delegated.max_questions) {
        prep.partial_reasons.push(reason);
    }
    if questions.is_empty() {
        // no questions -> degrade to baseline investigator
        prep.partial_reasons
            .push("lead produced no questions; fell back to baseline".into());
        tracing::info!("delegated: lead returned no questions; running baseline investigator");
        return super::baseline::investigate(cfg, req, prep).await;
    }

    // ---- 2. workers concurrently ----
    let worker_routes = cfg.models.workers.as_deref().unwrap_or(&[]);
    let worker_terminal = submit_worker_result_spec(&cfg.playbook);
    let worker_tb = std::sync::Arc::new(prep.toolbox.restricted(WORKER_TOOLS));
    let worker_cache_key = super::cache_key_from_fingerprint(&fingerprint, "workers", None);
    // Create clients in lane order so scripted conversations pop deterministically.
    let mut worker_clients = Vec::new();
    for (i, _q) in questions.iter().enumerate() {
        let route = select_worker_route(worker_routes, &cfg.models.investigator, i);
        let c = match make_client(
            route,
            "workers",
            Some(worker_cache_key.clone()),
            prep.ledger.clone(),
            cfg.budget.run_max_requests,
            cfg.budget.retries,
            &worker_terminal.name,
        ) {
            Ok(c) => c,
            Err(e) => return Err(e.into()),
        };
        worker_clients.push(c);
    }
    let max_req = cfg.budget.run_max_requests;
    let worker_context = prep.guidance.prompt_block() + &prep.tracked_block(cfg.review.validate);
    let worker_system: std::sync::Arc<str> = std::sync::Arc::from(format!(
        "{}\n\n{}",
        prompts::WORKER,
        cfg.playbook.classes_block()
    ));
    let lane_futs = questions.iter().enumerate().map(|(i, q)| {
        let client = worker_clients[i].clone();
        let worker_model = select_worker_route(worker_routes, &cfg.models.investigator, i)
            .model
            .clone();
        let tb = worker_tb.clone();
        let terminal = worker_terminal.clone();
        let ledger = prep.ledger.clone();
        let timing = prep.timing.clone();
        let wall = prep.wall;
        let worker_system = worker_system.clone();
        let qid = plan_question_id(&q.id, i);
        let qtext = format!(
            "Question {}: {}\n\nSymbols to start from: {}\n\nExpected evidence: {}\n\nStop condition: {}\n\nFiles to look at first: {}\n\nDiff (context):\n{}",
            qid,
            q.question,
            q.symbols.join(", "),
            q.expected_evidence,
            q.stop_condition,
            q.files_hint.join(", "),
            diff_text,
        ) + &worker_context;
        async move {
            let lane_start = std::time::Instant::now();
            if ledger.request_count() >= max_req || lane_start >= investigation_deadline {
                timing.record(
                    "lane",
                    &format!("worker:{qid}"),
                    lane_start,
                    wall,
                    "skipped",
                );
                return (i, qid, worker_model, None, lane_start);
            }
            let budget = clamp_budget(
                cfg.delegated.worker_max_tool_calls,
                cfg.delegated.worker_max_seconds,
                investigation_deadline,
            );
            let run = tokio::time::timeout_at(
                investigation_deadline.into(),
                run_delegated_lane(
                    client.as_ref(),
                    &worker_system,
                    &qtext,
                    &tb,
                    &terminal,
                    &budget,
                    &worker_terminal_check,
                ),
            )
            .await;
            (i, qid, worker_model, Some(run), lane_start)
        }
    });
    let mut stream =
        futures_util::stream::iter(lane_futs).buffer_unordered(cfg.review.concurrency.max(1));
    let mut skipped = 0usize;
    let mut completed_reports: Vec<(usize, WorkerReport, Vec<String>)> = Vec::new();
    while let Some((i, qid, worker_model, run, lane_start)) = stream.next().await {
        let Some(run) = run else {
            skipped += 1;
            continue;
        };
        let mut lane_outcome = "ok";
        let mut lane_partials: Vec<String> = Vec::new();
        let report = match run {
            Ok(Ok(r)) => {
                prep.stats.repaired |= r.repaired;
                match r.final_call {
                    Some(call) => {
                        let a = &call.arguments;
                        let result = a["result"].as_str().unwrap_or("answered").to_string();
                        let answer = a["answer"].as_str().unwrap_or("").to_string();
                        let mut gaps: Vec<String> = a["gaps"]
                            .as_array()
                            .map(|g| {
                                g.iter()
                                    .filter_map(|x| x.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        if unparsed(a) {
                            // nothing read below is in it
                            lane_partials.push(format!("worker {qid} report was not valid JSON"));
                            gaps.push(format!("question {qid}: worker report was unreadable"));
                            lane_outcome = "ok:malformed";
                        }
                        let mut findings_problem = false;
                        let mut findings = if let Some(cf) = a.get("candidate_findings")
                            && !cf.is_null()
                        {
                            let parsed =
                                parse_findings_checked(&serde_json::json!({"findings": cf}));
                            prep.stats.malformed_findings += parsed.dropped;
                            if let Some(p) = parsed.problem {
                                findings_problem = true;
                                lane_partials.push(format!(
                                    "worker {qid} candidate findings incomplete: {p}"
                                ));
                                lane_outcome = "ok:malformed";
                            }
                            parsed.findings
                        } else {
                            vec![]
                        };
                        if !findings.is_empty() && lane_outcome == "ok" {
                            lane_outcome = "ok:candidates";
                        }
                        for f in &mut findings {
                            f.source = format!("delegated:worker:{qid}");
                            f.sources = vec![f.source.clone()];
                        }
                        // Parsed findings are rendered separately below; omit valid
                        // `candidate_findings` from the raw summary to avoid duplicating them.
                        let raw = {
                            let stripped = if !findings.is_empty() && !findings_problem {
                                a.as_object().map(|obj| {
                                    let mut cloned = obj.clone();
                                    cloned.remove("candidate_findings");
                                    serde_json::Value::Object(cloned)
                                })
                            } else {
                                None
                            };
                            let val = stripped.as_ref().unwrap_or(a);
                            let s = serde_json::to_string_pretty(val).unwrap_or_default();
                            crate::text::truncate_bytes(&s, 6000)
                        };
                        WorkerReport {
                            question_id: qid.clone(),
                            result,
                            answer,
                            raw,
                            findings,
                            gaps,
                        }
                    }
                    None => {
                        lane_outcome = match r.stopped {
                            crate::agent::StopReason::TimeBudget => "timeout",
                            crate::agent::StopReason::ToolBudget => "tool_budget",
                            _ => "error",
                        };
                        WorkerReport {
                            question_id: qid.clone(),
                            result: "blocked".into(),
                            answer: format!("worker stopped without submitting ({})", r.stopped),
                            raw: String::new(),
                            findings: vec![],
                            gaps: vec![format!("question {qid}: worker did not submit")],
                        }
                    }
                }
            }
            Ok(Err(e)) => {
                lane_outcome = "error";
                WorkerReport {
                    question_id: qid.clone(),
                    result: "blocked".into(),
                    answer: format!("worker failed: {e}"),
                    raw: String::new(),
                    findings: vec![],
                    gaps: vec![format!("question {qid}: worker failed: {e}")],
                }
            }
            Err(_) => {
                lane_outcome = "timeout";
                WorkerReport {
                    question_id: qid.clone(),
                    result: "blocked".into(),
                    answer: "worker reached investigation deadline".into(),
                    raw: String::new(),
                    findings: vec![],
                    gaps: vec![format!("question {qid}: investigation deadline reached")],
                }
            }
        };
        prep.timing.record(
            "lane",
            &format!("worker:{qid}"),
            lane_start,
            prep.wall,
            lane_outcome,
        );
        if report.result == "blocked" {
            lane_partials.push(worker_failure_reason(i, &worker_model, &report.answer));
        }
        completed_reports.push((i, report, lane_partials));
    }
    // Sort by question index so synthesis input, prompt cache, and attribution are deterministic.
    completed_reports.sort_by_key(|(i, _, _)| *i);
    let mut reports: Vec<WorkerReport> = Vec::with_capacity(completed_reports.len());
    for (_, report, lane_partials) in completed_reports {
        prep.partial_reasons.extend(lane_partials);
        reports.push(report);
    }
    if skipped > 0 {
        prep.partial_reasons.push(format!(
            "investigation deadline or run budget exhausted before {skipped} lanes"
        ));
    }
    for r in &reports {
        for g in &r.gaps {
            prep.coverage_gaps.push(g.clone());
        }
        if r.result == "blocked" {
            prep.coverage_gaps
                .push(format!("question {} blocked: {}", r.question_id, r.answer));
        }
    }

    // ---- 3. lead synthesizes ----
    if std::time::Instant::now() >= investigation_deadline {
        prep.timing.record(
            "synthesis",
            "lead",
            std::time::Instant::now(),
            prep.wall,
            "skipped",
        );
        prep.partial_reasons
            .push("investigation deadline reached before lead synthesis".into());
        return Ok(reports.into_iter().flat_map(|r| r.findings).collect());
    }
    let mut worker_section = String::new();
    // Findings the lead is not shown cannot be in its list; they go to
    // validation as they are.
    let mut unseen: Vec<Finding> = vec![];
    for r in &reports {
        worker_section.push_str(&format!(
            "\n### Worker report for {}\n\n{}\n",
            r.question_id, r.raw
        ));
        if !r.findings.is_empty() {
            let (structured, shown) = shown_findings(&r.findings);
            worker_section.push_str(&format!(
                "\nParsed candidate findings for {}:\n{structured}\n",
                r.question_id
            ));
            let hidden = &r.findings[shown..];
            if !hidden.is_empty() {
                worker_section.push_str(&format!(
                    "({} more did not fit here and are validated without you.)\n",
                    hidden.len()
                ));
                unseen.extend_from_slice(hidden);
            }
        }
    }
    let synth_user = format!(
        "PR title: {}\n\nDiff summary:\n{}\n\nWorker reports:\n{}",
        req.title.as_deref().unwrap_or("(untitled)"),
        diff_text,
        worker_section,
    ) + &prep.guidance.prompt_block()
        + &prep.tracked_block(cfg.review.validate);
    let synth_system = format!(
        "{}\n\n{}",
        prompts::LEAD_SYNTHESIZE,
        cfg.playbook.classes_block()
    );
    let synth_terminal = submit_findings_spec(&cfg.playbook);
    let lead2 = make_client(
        &lead_route,
        "lead",
        Some(super::cache_key_from_fingerprint(
            &fingerprint,
            "lead",
            None,
        )),
        prep.ledger.clone(),
        cfg.budget.run_max_requests,
        cfg.budget.retries,
        &synth_terminal.name,
    )?;
    let read_only_tb = std::sync::Arc::new(prep.toolbox.restricted(&["read_file", "read_skill"]));
    let synth_start = std::time::Instant::now();
    let run = tokio::time::timeout_at(
        investigation_deadline.into(),
        run_agent_checked(
            lead2.as_ref(),
            &synth_system,
            &[&synth_user],
            &read_only_tb,
            &synth_terminal,
            &prep.budget(4, cfg.budget.agent_max_seconds),
            &findings_terminal_check,
        ),
    )
    .await;
    let run = match run {
        Ok(run) => run?,
        Err(_) => {
            prep.timing
                .record("synthesis", "lead", synth_start, prep.wall, "timeout");
            prep.partial_reasons
                .push("lead synthesis reached investigation deadline".into());
            return Ok(reports.into_iter().flat_map(|r| r.findings).collect());
        }
    };
    prep.stats.repaired |= run.repaired;
    let synth_outcome = match run.stopped {
        crate::agent::StopReason::Terminal if run.final_call.is_none() => "error",
        crate::agent::StopReason::Terminal => "ok",
        crate::agent::StopReason::TimeBudget => "timeout",
        crate::agent::StopReason::ToolBudget => "tool_budget",
        _ => "error",
    };
    prep.timing
        .record("synthesis", "lead", synth_start, prep.wall, synth_outcome);
    let mut candidates: Vec<Finding> = vec![];
    match run.stopped {
        crate::agent::StopReason::Terminal => {
            if let Some(call) = &run.final_call {
                prep.coverage = call.arguments["coverage"]
                    .as_str()
                    .unwrap_or("(none)")
                    .to_string();
                let unchecked = parse_not_checked(&serde_json::json!({
                    "not_checked": call.arguments.get("not_checked")
                        .or_else(|| call.arguments.get("unresolved"))
                }));
                if !unchecked.is_empty() {
                    prep.partial_reasons.push(format!(
                        "lead synthesis reported {} unchecked area(s)",
                        unchecked.len()
                    ));
                    prep.coverage_gaps.extend(unchecked);
                }
                let parsed = parse_findings_checked(&call.arguments);
                prep.stats.malformed_findings += parsed.dropped;
                if let Some(p) = parsed.problem {
                    prep.partial_reasons
                        .push(format!("lead synthesis submission incomplete: {p}"));
                }
                candidates = parsed.findings;
                for c in &mut candidates {
                    // attribute to the worker whose candidate matches, else lead
                    let origin = reports.iter().find_map(|r| {
                        r.findings
                            .iter()
                            .find(|wf| wf.defect_key == c.defect_key || wf.file == c.file)
                            .map(|_| format!("delegated:worker:{}", r.question_id))
                    });
                    c.source = origin.unwrap_or_else(|| "delegated:lead".into());
                    c.sources = vec![c.source.clone()];
                }
                add_unseen(&mut candidates, unseen);
            } else {
                prep.partial_reasons
                    .push("lead synthesis ended without a submission".into());
                for r in reports {
                    candidates.extend(r.findings);
                }
            }
        }
        other => {
            prep.partial_reasons
                .push(format!("lead synthesis stopped early: {other}"));
            // fall back to the workers' raw candidates rather than lose them
            for r in reports {
                candidates.extend(r.findings);
            }
        }
    }
    Ok(candidates)
}

/// Add findings the lead was not shown. For a defect the lead also reported,
/// its checked claim stays, with the evidence of both and the higher severity,
/// so a low rating cannot drop the finding before validation.
fn add_unseen(candidates: &mut Vec<Finding>, unseen: Vec<Finding>) {
    let from_lead = candidates.len();
    for u in unseen {
        match candidates[..from_lead]
            .iter_mut()
            .find(|c| same_defect(c, &u))
        {
            Some(c) => {
                c.severity = c.severity.max(u.severity);
                c.supporting_evidence.extend(u.supporting_evidence);
            }
            None => candidates.push(u),
        }
    }
}

fn select_worker_route<'a>(
    workers: &'a [crate::config::ModelRoute],
    investigator: &'a crate::config::ModelRoute,
    question_index: usize,
) -> &'a crate::config::ModelRoute {
    workers
        .iter()
        .filter(|w| !w.model.is_empty())
        .cycle()
        .nth(question_index)
        .unwrap_or(investigator)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::diff::DiffSet;
    use crate::findings::Severity;
    use crate::provider::{LedgerEntry, LedgerHandle};
    use crate::tools::ToolBox;
    use crate::vera::VeraClient;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[test]
    fn a_low_lead_rating_does_not_hide_a_high_unseen_finding() {
        let finding = |file: &str, severity: &str, claim: &str| -> Finding {
            let evidence =
                serde_json::json!({"path": format!("{claim}.rs"), "start_line": 1, "note": "n"});
            parse_findings_checked(&serde_json::json!({"findings": [{
                "defect_key": "k", "severity": severity, "file": file, "start_line": 3,
                "title": "t", "claim": claim, "trigger": "x", "impact": "y",
                "introduced_by_change": true, "supporting_evidence": [evidence]
            }]}))
            .findings
            .remove(0)
        };
        let mut candidates = vec![finding("a.rs", "low", "lead")];
        let unseen = vec![
            finding("a.rs", "high", "a longer worker claim"),
            finding("b.rs", "medium", "worker"),
        ];
        add_unseen(&mut candidates, unseen);
        assert_eq!(candidates[0].supporting_evidence.len(), 2);
        let got: Vec<_> = candidates
            .iter()
            .map(|c| (c.file.as_str(), c.severity, c.claim.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("a.rs", Severity::High, "lead"),
                ("b.rs", Severity::Medium, "worker")
            ]
        );
    }

    fn cfg() -> Config {
        serde_saphyr::from_str(
            r#"
review: {strategy: delegated, concurrency: 2}
models:
  investigator: {protocol: openai-chat, base_url: "http://127.0.0.1:1", api_key_env: REVERA_TEST_KEY, model: m}
  validator: {protocol: openai-chat, base_url: "http://127.0.0.1:1", api_key_env: REVERA_TEST_KEY, model: m}
  workers:
    - {protocol: openai-chat, base_url: "http://127.0.0.1:1", api_key_env: REVERA_TEST_KEY, model: w0}
    - {protocol: openai-chat, base_url: "http://127.0.0.1:1", api_key_env: REVERA_TEST_KEY, model: w1}
vera: {}
"#,
        )
        .unwrap()
    }

    fn q(id: &str) -> PlanQuestion {
        PlanQuestion {
            id: id.into(),
            question: "q".into(),
            symbols: vec![],
            expected_evidence: String::new(),
            stop_condition: String::new(),
            files_hint: vec![],
        }
    }

    #[test]
    fn plan_capped_at_max_questions() {
        let mut v: Vec<PlanQuestion> = (0..10).map(|i| q(&format!("q{i}"))).collect();
        v.truncate(4);
        assert_eq!(v.len(), 4);
        assert_eq!(v[3].id, "q3");
        assert!(
            plan_terminal_check(&serde_json::json!({
                "questions": [{"id": "q1", "question": "   "}]
            }))
            .is_err()
        );
        assert!(
            plan_terminal_check(&serde_json::json!({
                "questions": [
                    {"id": "q1", "question": "Check A"},
                    {"id": "q1", "question": "Check B"}
                ]
            }))
            .is_err()
        );
        assert!(
            plan_terminal_check(&serde_json::json!({
                "questions": [
                    {"id": "q1", "question": "Check A"},
                    {"id": "q2", "question": "Check B"}
                ]
            }))
            .is_ok()
        );
    }

    #[test]
    fn questions_and_findings_that_do_not_fit_are_not_lost_silently() {
        let mut questions: Vec<PlanQuestion> = (0..5).map(|i| q(&format!("q{i}"))).collect();
        let reason = cap_questions(&mut questions, 4).unwrap();
        assert_eq!(questions.len(), 4);
        assert!(reason.contains("5 questions") && reason.contains("first 4"));
        assert!(cap_questions(&mut questions, 4).is_none());

        let finding = |n: usize| -> Finding {
            serde_json::from_value(serde_json::json!({
                "defect_key": format!("k{n}"), "severity": "high", "file": "a.rs",
                "start_line": n, "title": "t", "claim": "c".repeat(1500), "trigger": "t",
                "impact": "i", "introduced_by_change": true, "supporting_evidence": [],
            }))
            .unwrap()
        };
        let findings: Vec<Finding> = (1..=8).map(finding).collect();
        let (text, shown) = shown_findings(&findings);
        assert!((1..8).contains(&shown), "{shown}");
        // what is shown is whole, and the rest is known
        let parsed: Vec<Finding> = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed.len(), shown);
        assert_eq!(shown_findings(&findings[..1]).1, 1);
        // one that does not fit is not shown in part, wherever a cut would fall
        for pad in 0..4 {
            let mut large = finding(1);
            large.claim = "x".repeat(pad) + &"\u{1f980}".repeat(2000);
            assert_eq!(shown_findings(&[large]), ("[]".to_string(), 0));
        }

        // a report the adapter could not parse is sent back once
        let cut = serde_json::json!({"_raw": "{\"result\": \"answered\", \"candidate_fin"});
        assert!(worker_terminal_check(&cut).is_err());
        assert!(worker_terminal_check(&serde_json::json!({"result": "answered"})).is_ok());
        // a readable report may have a field of that name
        assert!(
            worker_terminal_check(&serde_json::json!({"result": "answered", "_raw": null})).is_ok()
        );
    }

    #[test]
    fn worker_routing_round_robins() {
        let c = cfg();
        let workers = c.models.workers.as_deref().unwrap();
        let assigned: Vec<String> = (0..5)
            .map(|i| {
                select_worker_route(workers, &c.models.investigator, i)
                    .model
                    .clone()
            })
            .collect();
        assert_eq!(assigned, ["w0", "w1", "w0", "w1", "w0"]);
        let empty: Vec<crate::config::ModelRoute> = vec![];
        let assigned: Vec<String> = (0..5)
            .map(|i| {
                select_worker_route(&empty, &c.models.investigator, i)
                    .model
                    .clone()
            })
            .collect();
        assert!(assigned.iter().all(|model| model == "m"));
    }

    #[test]
    fn blocked_worker_reason_is_partial_specific() {
        let reason = worker_failure_reason(2, "worker-model", "worker stopped without submitting");
        assert_eq!(
            reason,
            "worker 2 (worker-model) did not complete: worker stopped without submitting"
        );
    }

    #[tokio::test]
    async fn failed_plan_repair_keeps_parseable_questions_and_reports_failure() {
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("plan.json");
        let args = serde_json::json!({"questions": [{"question":"Which caller changed?"}, null]});
        let script = serde_json::json!({"roles":{"lead":[[
            {"tool_calls":[{"name":"submit_plan","arguments":args}]},
            {"expect_tool_result_contains":"force a provider error"}
        ]]}});
        std::fs::write(&path, script.to_string()).unwrap();
        let terminal = terminal_submit_plan_spec();
        let client = crate::provider::scripted::ScriptedClient::new(
            &path,
            "lead",
            LedgerHandle::new(),
            &terminal.name,
        )
        .unwrap();
        let tools = ToolBox::new(
            data.path().into(),
            Arc::new(DiffSet::default()),
            Arc::new(VeraClient::disabled(data.path())),
            1000,
        );
        let run = run_delegated_lane(
            &client,
            "system",
            "user",
            &tools,
            &terminal,
            &crate::agent::AgentBudget {
                max_tool_calls: 6,
                max_seconds: 60,
            },
            &plan_terminal_check,
        )
        .await
        .unwrap();
        assert!(matches!(
            run.stopped,
            crate::agent::StopReason::ProviderError(_)
        ));
        assert_eq!(run.final_call.unwrap().arguments, args);
    }

    #[tokio::test]
    async fn run_budget_skips_lanes() {
        let mut c = cfg();
        let ledger = LedgerHandle::new();
        // The planner's one request exhausts the remaining budget before workers start.
        ledger.record(LedgerEntry {
            route: "r".into(),
            model: "m".into(),
            ..Default::default()
        });
        c.budget.run_max_requests = 2;
        let data = tempfile::tempdir().unwrap();
        let repo = data.path().to_path_buf();
        let script = serde_json::json!({"roles": {"lead": [
            [{"tool_calls": [{"name": "submit_plan", "arguments": {"questions":
                (0..3).map(|i| serde_json::json!({"id": format!("q{i}"), "question": "Check behavior"})).collect::<Vec<_>>()
            }}]}],
            [{"tool_calls": [{"name": "submit_findings", "arguments": {"findings": [], "coverage": "Workers skipped"}}]}]
        ]}});
        crate::fsutil::write_atomic_in(
            data.path(),
            "script.json",
            &serde_json::to_vec(&script).unwrap(),
        )
        .unwrap();
        c.models.investigator.protocol = crate::config::Protocol::Scripted;
        c.models.investigator.script = Some(repo.join("script.json"));
        c.models.workers = None;
        let req = ReviewRequest {
            repo: repo.clone(),
            base: "b".into(),
            head: Some("h".into()),
            title: None,
            body: String::new(),
            strategy_override: None,
            force: false,
            repository_public: false,
        };
        let vera = Arc::new(VeraClient {
            exe: "true".into(),
            repo_root: repo.clone(),
            env: vec![],
            backend: "local".into(),
            exclude: vec![],
            home: repo.clone(),
            rerank: None,
            embedding_pairs: vec![],
            index_key: String::new(),
            rerank_fallbacks: Default::default(),
            semantic_fallbacks: Default::default(),
            deadline: None,
        });
        let diff = Arc::new(DiffSet::default());
        let toolbox = Arc::new(ToolBox::new(repo.clone(), diff.clone(), vera.clone(), 1000));
        let mut prep = crate::pipeline::common::Prepared {
            repo,
            base_sha: "b".into(),
            head_sha: "h".into(),
            strategy_name: "delegated".into(),
            diff,
            patch_id: String::new(),
            review_key: String::new(),
            vera,
            toolbox,
            ledger: ledger.clone(),
            state: ReviewState::default(),
            rechecks: vec![],
            resolved_titles: vec![],
            partial_reasons: vec![],
            retrieval_unavailable: None,
            stats: Default::default(),
            guidance: Default::default(),
            coverage: String::new(),
            coverage_gaps: vec![],
            report_note: None,
            deadline: Instant::now() + Duration::from_secs(60),
            reserve: Duration::ZERO,
            wall: Instant::now(),
            timing: crate::timing::Recorder::default(),
            intent: String::new(),
        };
        let findings = delegated_candidates(&c, &req, &mut prep).await.unwrap();
        assert!(findings.is_empty());
        assert_eq!(
            prep.partial_reasons,
            ["investigation deadline or run budget exhausted before 3 lanes"]
        );
        let timing = prep.timing.finish(prep.wall);
        let lanes: Vec<_> = timing.phases.iter().filter(|p| p.phase == "lane").collect();
        assert_eq!(lanes.len(), 3);
        assert!(lanes.iter().all(|p| p.outcome == "skipped"));
        assert!(
            ledger
                .0
                .lock()
                .unwrap()
                .entries
                .iter()
                .all(|e| e.role != "workers")
        );
    }

    #[test]
    fn prompts_match_terminal_tool_schemas() {
        let playbook = crate::playbook::Playbook::builtin();
        assert!(prompts::WORKER.contains(&submit_worker_result_spec(&playbook).name));
        assert!(!prompts::WORKER.contains("submit_report"));
        assert!(prompts::LEAD_PLAN.contains(&terminal_submit_plan_spec().name));
        assert!(prompts::LEAD_SYNTHESIZE.contains(&submit_findings_spec(&playbook).name));
        assert!(prompts::LEAD_SYNTHESIZE.contains("`not_checked`"));
        assert!(!prompts::LEAD_SYNTHESIZE.contains("`unresolved`"));
        assert!(prompts::INVESTIGATOR.contains(&submit_findings_spec(&playbook).name));
        assert!(prompts::VALIDATOR.contains(&crate::tools::terminal_submit_verdict_spec().name));
        assert!(prompts::DEDUP.contains("submit_groups"));
    }
}
