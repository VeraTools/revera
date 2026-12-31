use crate::provider::{ChatMessage, ModelClient, ProviderError, ToolCall, ToolSpec};
use crate::tools::ToolBox;
use std::time::Duration;
use tokio::time::Instant;

/// Tools available to one agent. Fix agents use a separate, confined dispatcher;
/// the review toolbox and the loop's budgeting/terminal semantics are unchanged.
#[async_trait::async_trait]
pub trait AgentTools: Send + Sync {
    fn specs(&self) -> Vec<ToolSpec>;
    async fn call(&self, name: &str, args: serde_json::Value) -> String;
}

#[async_trait::async_trait]
impl AgentTools for ToolBox {
    fn specs(&self) -> Vec<ToolSpec> {
        ToolBox::specs(self)
    }
    async fn call(&self, name: &str, args: serde_json::Value) -> String {
        ToolBox::call(self, name, args).await
    }
}

#[async_trait::async_trait]
impl<T: AgentTools> AgentTools for std::sync::Arc<T> {
    fn specs(&self) -> Vec<ToolSpec> {
        (**self).specs()
    }
    async fn call(&self, name: &str, args: serde_json::Value) -> String {
        (**self).call(name, args).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Terminal,
    ToolBudget,
    TimeBudget,
    NoTerminalCall,
    /// Carries `ProviderError::public_reason`, never provider text.
    ProviderError(&'static str),
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProviderError(why) => f.write_str(why),
            other => write!(f, "{other:?}"),
        }
    }
}

#[derive(Debug)]
pub struct AgentRun {
    pub final_call: Option<ToolCall>,
    pub transcript_len: usize,
    pub tool_calls: u32,
    pub stopped: StopReason,
    /// The terminal call failed `check`, or conflicted with another one in the
    /// same reply, and was sent back (the last result is `final_call`).
    pub repaired: bool,
}

/// Validates a terminal call's arguments; `Err(msg)` is fed back to the
/// model once as a tool result so it can resubmit.
pub type TerminalCheck<'a> = &'a (dyn Fn(&serde_json::Value) -> Result<(), String> + Sync);

#[derive(Debug, Clone)]
pub struct AgentBudget {
    pub max_tool_calls: u32,
    pub max_seconds: u64,
}

/// Run a batch of tool calls concurrently under a shared deadline. Any sibling
/// that finishes before `limit` keeps its real output; only calls still in
/// flight when `limit` expires receive a time-budget error.
async fn run_tool_calls_bounded(
    toolbox: &dyn AgentTools,
    calls: &[ToolCall],
    limit: Duration,
) -> (Vec<(String, String, String)>, bool) {
    let deadline = tokio::time::Instant::now() + limit;
    let results = futures_util::future::join_all(calls.iter().map(|c| {
        let name = c.name.clone();
        let args = c.arguments.clone();
        let id = c.id.clone();
        async move {
            match tokio::time::timeout_at(deadline, toolbox.call(&name, args)).await {
                Ok(res) => ((id, name, res), false),
                Err(_) => (
                    (id, name, r#"{"error":"not executed: time budget"}"#.into()),
                    true,
                ),
            }
        }
    }))
    .await;
    let timed_out = results.iter().any(|(_, t)| *t);
    let out = results.into_iter().map(|(r, _)| r).collect();
    (out, timed_out)
}

/// Try to interpret a bare-text assistant reply as the terminal tool's args.
/// The object must carry at least one of the terminal tool's required
/// properties, so an unrelated `{}` or prose-with-JSON is not mistaken for
/// a submission.
fn text_as_terminal(content: &str, terminal_tool: &ToolSpec) -> Option<ToolCall> {
    let t = content.trim();
    let t = t
        .strip_prefix("```json")
        .or_else(|| t.strip_prefix("```"))
        .and_then(|s| s.strip_suffix("```"))
        .map(|s| s.trim())
        .unwrap_or(t);
    let v: serde_json::Value = serde_json::from_str(t).ok()?;
    let required: Vec<&str> = terminal_tool.parameters["required"]
        .as_array()
        .map(|a| a.iter().filter_map(|r| r.as_str()).collect())
        .unwrap_or_default();
    let has_required = match v.as_object() {
        Some(o) => required.is_empty() || required.iter().any(|r| o.contains_key(*r)),
        None => false,
    };
    if has_required {
        return Some(ToolCall {
            id: "text-terminal".into(),
            name: String::new(),
            arguments: v,
        });
    }
    None
}

pub async fn run_agent(
    client: &dyn ModelClient,
    system: &str,
    user: &str,
    toolbox: &dyn AgentTools,
    terminal_tool: &ToolSpec,
    budget: &AgentBudget,
) -> Result<AgentRun, ProviderError> {
    run_agent_checked(
        client,
        system,
        &[user],
        toolbox,
        terminal_tool,
        budget,
        &|_| Ok(()),
    )
    .await
}

/// Join differing submissions of one reply when they are lists of candidates
/// or questions, which later steps check one by one. `None` for anything that
/// must be a single decision, such as a verdict or a fix.
fn merge_submissions(
    terminal_tool: &ToolSpec,
    submissions: &[&serde_json::Value],
) -> Option<serde_json::Value> {
    use serde_json::Value;
    let list = match terminal_tool.name.as_str() {
        "submit_findings" => "findings",
        "submit_plan" => "questions",
        "submit_worker_result" => "candidate_findings",
        _ => return None,
    };
    let mut out = serde_json::Map::new();
    let mut items: Vec<Value> = vec![];
    for (i, args) in submissions.iter().enumerate() {
        if submissions[..i].contains(args) {
            continue;
        }
        match &args[list] {
            Value::Array(a) => items.extend(a.iter().cloned()),
            Value::Null if list == "candidate_findings" && args.get("_raw").is_none() => {}
            // an unreadable submission counts as one malformed entry, so the
            // terminal check rejects it and the run reports it as incomplete
            _ => items.push(Value::Null),
        }
        for (key, value) in args.as_object().into_iter().flatten() {
            if key == list || key == "_raw" {
                continue;
            }
            match (out.get_mut(key), value) {
                (None, v) => {
                    out.insert(key.clone(), v.clone());
                }
                (Some(slot @ Value::Null), v) => *slot = v.clone(),
                (Some(Value::Array(a)), Value::Array(b)) => a.extend(b.iter().cloned()),
                (Some(Value::String(a)), Value::String(b)) if a != b => {
                    if key != "result" {
                        a.push('\n');
                        a.push_str(b);
                    } else if b == "blocked" {
                        a.clone_from(b);
                    }
                }
                _ => {}
            }
        }
    }
    out.insert(list.into(), Value::Array(items));
    Some(Value::Object(out))
}

/// Capability note appended to every system prompt, derived from the tool
/// specs actually sent so the prompt never claims tools the run lacks.
/// Depends only on the tool set, so it keeps the cached prefix stable.
pub fn tool_note(specs: &[ToolSpec]) -> String {
    let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
    if names.is_empty() {
        return "Tool note: no repository tools in this step.".into();
    }
    let list = names.join(", ");
    if names.iter().any(|n| n.starts_with("vera_")) {
        format!("Tool note: tools in this run: {list}. The Vera index is available.")
    } else {
        format!(
            "Tool note: tools in this run: {list}. No semantic index is available: find callers and related code with lexical search, and do not claim semantic or repository-wide coverage."
        )
    }
}

/// Minimum time that must remain for a repair round to be attempted.
const REPAIR_MIN_LEFT: Duration = Duration::from_secs(15);

/// Allowance for the single completion that answers the "budget exhausted"
/// notice once the time budget is already spent.
pub(crate) const TERMINAL_GRACE: Duration = Duration::from_secs(20);

/// Like `run_agent`, but the terminal call's arguments are validated with
/// `check`. On failure (and while time remains) the error is returned to
/// the model once and it may resubmit; the second submission is final.
/// Every provider request and tool batch is bounded by the remaining
/// time budget, so a hung provider or tool cannot outlive the deadline.
/// Each `user` part is its own message, so runs that start with the same
/// parts can share a cached prefix.
pub async fn run_agent_checked(
    client: &dyn ModelClient,
    system: &str,
    user: &[&str],
    toolbox: &dyn AgentTools,
    terminal_tool: &ToolSpec,
    budget: &AgentBudget,
    check: TerminalCheck<'_>,
) -> Result<AgentRun, ProviderError> {
    let mut specs = toolbox.specs();
    let system = format!("{system}\n\n{}", tool_note(&specs));
    let mut messages = vec![ChatMessage::system(system)];
    messages.extend(user.iter().map(|part| ChatMessage::user(*part)));
    specs.push(terminal_tool.clone());
    let mut tool_calls = 0u32;
    let mut nudged = false;
    let mut repaired = false;
    let mut budget_notice_sent = false;
    let mut budget_reminded = false;
    let mut budget_warned = false;
    let mut budget_stop = StopReason::ToolBudget;
    // a forced submission should say what it did not finish, so the run
    // reports partial coverage instead of looking complete
    let unfinished = if terminal_tool.parameters["properties"]
        .get("not_checked")
        .is_some()
    {
        " Include every finding you already have, and list each changed area you did not finish checking in `not_checked`."
    } else if terminal_tool.name == "submit_verdict" {
        " Submit `accepted` or `rejected` only if the code you already read settles it; otherwise submit `uncertain` and name the missing check."
    } else {
        ""
    };
    let start = Instant::now();
    let total = Duration::from_secs(budget.max_seconds);
    // Ordinary turns run against a soft deadline; the last part of the budget
    // is reserved for the wrap-up turn that answers the budget notice. A
    // reasoning model can spend a minute on one completion, so a request
    // still in flight at the hard deadline used to be cut off with nothing
    // submitted, discarding every candidate found so far.
    let reserve = (total / 5)
        .clamp(Duration::from_secs(10), Duration::from_secs(90))
        .min(total / 4);
    let soft = total - reserve;
    // A soft-deadline timeout gets only the reserve. A successful late turn
    // may instead receive grace if its notice is sent after the hard deadline.
    let mut soft_timed_out = false;
    let mut hard_notice_grace = false;
    let mut mixed_edit_retried = false;
    let mut conflict_retried = false;
    let wrap_up = |name: &str| {
        ChatMessage::user(format!(
            "Budget exhausted; call {name} now with what you have.{unfinished}"
        ))
    };
    let hard_left = || total.saturating_sub(start.elapsed());
    let soft_deadline = |slowest_reply: Duration| {
        let adaptive_reserve = (slowest_reply * 2).min(total / 2);
        soft.min(total - adaptive_reserve)
    };
    // The soft minimum must never extend an await beyond the hard deadline.
    let soft_left = |deadline: Duration| {
        deadline
            .saturating_sub(start.elapsed())
            .max(Duration::from_secs(1))
            .min(hard_left())
    };

    // a tool-budget stop gets one reminder only while a useful reply fits
    let time_left = || total.saturating_sub(start.elapsed()) >= REPAIR_MIN_LEFT;

    // Once replies have shown how long they take, the submission is
    // requested while two more still fit (this one and a repair or slow
    // final reply), instead of cutting a request off at the deadline and
    // losing everything found so far.
    let mut slowest_reply = Duration::ZERO;

    loop {
        // past the soft deadline, or once the slowest reply so far would
        // no longer fit twice (this one and a repair or slow final reply)
        let effective_soft = soft_deadline(slowest_reply);
        let time_up = start.elapsed() > effective_soft;
        let tools_up = tool_calls >= budget.max_tool_calls;
        if (time_up || tools_up) && !budget_notice_sent {
            budget_notice_sent = true;
            hard_notice_grace = time_up && start.elapsed() >= total && !soft_timed_out;
            budget_stop = if time_up {
                StopReason::TimeBudget
            } else {
                StopReason::ToolBudget
            };
            messages.push(wrap_up(&terminal_tool.name));
        } else if !budget_warned
            && !budget_notice_sent
            && budget.max_tool_calls >= 10
            && budget.max_tool_calls - tool_calls <= budget.max_tool_calls / 5
        {
            // an early heads-up lets the model plan its submission instead
            // of being cut off mid-investigation
            budget_warned = true;
            messages.push(ChatMessage::user(format!(
                "{} tool calls left. Finish the checks that matter most, then call {}.{unfinished}",
                budget.max_tool_calls - tool_calls,
                terminal_tool.name
            )));
        }

        // the grace allowance is for a notice sent once the hard budget is
        // already spent; a notice sent between the soft and the hard deadline
        // gets only what is left of the budget, so the run never outlives it
        let limit = if budget_notice_sent {
            if hard_notice_grace {
                TERMINAL_GRACE
            } else {
                hard_left()
            }
        } else {
            soft_left(effective_soft)
        };
        if limit.is_zero() {
            return Ok(AgentRun {
                final_call: None,
                transcript_len: messages.len(),
                tool_calls,
                stopped: StopReason::TimeBudget,
                repaired,
            });
        }
        // after the notice only the terminal tool is offered; some models
        // keep calling research tools while any are available
        let turn_specs = if budget_notice_sent {
            std::slice::from_ref(terminal_tool)
        } else {
            &specs[..]
        };
        // The wrap-up turn after a time-budget notice runs at low effort:
        // a reasoning model at full effort over a long transcript can need
        // more than the reserve, and then every candidate is lost.
        let asked = Instant::now();
        let mut extended = false;
        let outcome = {
            let mut call = if budget_notice_sent && budget_stop == StopReason::TimeBudget {
                client.complete_capped(&messages, turn_specs, crate::config::ReasoningEffort::Low)
            } else {
                client.complete(&messages, turn_specs)
            };
            let mut outcome = tokio::time::timeout(limit, &mut call).await;
            if outcome.is_err() && !budget_notice_sent {
                // dropping a reply already in flight wastes the request: let
                // it finish while the wrap-up keeps half of what is left, and
                // never less than the grace allowance
                let left = hard_left();
                let extra = left.saturating_sub((left / 2).max(TERMINAL_GRACE));
                if !extra.is_zero() {
                    extended = true;
                    outcome = tokio::time::timeout(extra, &mut call).await;
                }
            }
            outcome
        };
        let completion = match outcome {
            Ok(Ok(c)) => {
                slowest_reply = slowest_reply.max(asked.elapsed());
                c
            }
            // a request that fails while awaited past the soft deadline
            // still gets the wrap-up, which the next turn sends
            Ok(Err(e)) if extended => {
                tracing::warn!(
                    "model request failed after the soft deadline: {e}; requesting wrap-up"
                );
                continue;
            }
            Ok(Err(e)) => {
                tracing::warn!("model request failed: {e}");
                return Ok(AgentRun {
                    final_call: None,
                    transcript_len: messages.len(),
                    tool_calls,
                    stopped: StopReason::ProviderError(e.public_reason()),
                    repaired,
                });
            }
            Err(_) if !budget_notice_sent => {
                // the soft deadline passed mid-request: drop that
                // completion and ask for the submission in the reserve
                tracing::warn!("model request hit the soft deadline; requesting wrap-up");
                budget_notice_sent = true;
                budget_stop = StopReason::TimeBudget;
                soft_timed_out = true;
                messages.push(wrap_up(&terminal_tool.name));
                continue;
            }
            Err(_) => {
                tracing::warn!("model request exceeded the remaining time budget");
                return Ok(AgentRun {
                    final_call: None,
                    transcript_len: messages.len(),
                    tool_calls,
                    stopped: StopReason::TimeBudget,
                    repaired,
                });
            }
        };
        let msg = completion.message;
        messages.push(msg.clone());

        // a terminal submission (tool call or bare JSON text) is sent back
        // once for repair when `check` rejects it and time remains
        let repair_msg = |tc: &ToolCall, repaired: bool| -> Option<String> {
            let err = check(&tc.arguments).err()?;
            if repaired || total.saturating_sub(start.elapsed()) < REPAIR_MIN_LEFT {
                return None;
            }
            tracing::warn!("terminal call rejected, requesting one repair: {err}");
            Some(format!(
                "{err}. Call `{}` again with a corrected submission; this is the last attempt.",
                terminal_tool.name
            ))
        };

        if msg.tool_calls.is_empty() {
            if let Some(content) = &msg.content {
                if let Some(mut tc) = text_as_terminal(content, terminal_tool) {
                    tc.name = terminal_tool.name.clone();
                    // a text reply has no tool_call id to answer; the repair
                    // request becomes a user turn
                    if let Some(m) = repair_msg(&tc, repaired) {
                        repaired = true;
                        messages.push(ChatMessage::user(m));
                        continue;
                    }
                    return Ok(AgentRun {
                        final_call: Some(tc),
                        transcript_len: messages.len(),
                        tool_calls,
                        stopped: StopReason::Terminal,
                        repaired,
                    });
                }
                if !nudged && !budget_notice_sent {
                    nudged = true;
                    messages.push(ChatMessage::user(format!(
                        "Call `{}` to finish.",
                        terminal_tool.name
                    )));
                    continue;
                }
            } else if !nudged && !budget_notice_sent {
                nudged = true;
                messages.push(ChatMessage::user(format!(
                    "Call `{}` to finish.",
                    terminal_tool.name
                )));
                continue;
            }
            if budget_notice_sent {
                tracing::warn!(
                    "model answered the budget notice with text instead of {}",
                    terminal_tool.name
                );
                if budget_stop == StopReason::ToolBudget && !budget_reminded && time_left() {
                    budget_reminded = true;
                    messages.push(ChatMessage::user(format!(
                        "Tool budget exhausted. Call `{}` now with what you have.{unfinished}",
                        terminal_tool.name
                    )));
                    continue;
                }
            }
            return Ok(AgentRun {
                final_call: None,
                transcript_len: messages.len(),
                tool_calls,
                stopped: if budget_notice_sent {
                    budget_stop
                } else {
                    StopReason::NoTerminalCall
                },
                repaired,
            });
        }

        // check terminal first
        if let Some(c) = msg.tool_calls.iter().find(|c| c.name == terminal_tool.name) {
            let has_mutating_sibling = msg.tool_calls.iter().any(|o| {
                o.id != c.id
                    && matches!(
                        o.name.as_str(),
                        "replace_in_file" | "write_file" | "create_file" | "delete_file"
                    )
            });
            if has_mutating_sibling {
                // Allow at most one retry before the wrap-up notice while time
                // remains, counting it against the tool budget so repeated
                // edit+submit turns cannot spin until wall-time expiry.
                if !budget_notice_sent && !mixed_edit_retried && time_left() {
                    mixed_edit_retried = true;
                    tool_calls = tool_calls.saturating_add(1);
                    for other in &msg.tool_calls {
                        let msg = if other.id == c.id {
                            r#"{"error":"not executed: do not combine file edits with the terminal submission in one turn; apply edits first and then submit"}"#
                        } else {
                            r#"{"error":"not executed: retry this edit in a turn before submitting"}"#
                        };
                        messages.push(ChatMessage::tool(
                            other.id.clone(),
                            other.name.clone(),
                            msg.to_string(),
                        ));
                    }
                    continue;
                }
                // Fail closed once the retry is spent: the submission may
                // describe edits that were never executed, so it is not
                // accepted, and a wrap-up turn would invite the same claim.
                return Ok(AgentRun {
                    final_call: None,
                    transcript_len: messages.len(),
                    tool_calls,
                    stopped: if budget_notice_sent {
                        budget_stop
                    } else {
                        StopReason::NoTerminalCall
                    },
                    repaired,
                });
            }
            // Several submissions that differ: taking the first would drop
            // the findings of the others, or pick one of two verdicts.
            let submissions: Vec<&serde_json::Value> = msg
                .tool_calls
                .iter()
                .filter(|o| o.name == terminal_tool.name)
                .map(|o| &o.arguments)
                .collect();
            let mut merged = c.clone();
            if submissions.iter().any(|a| **a != c.arguments) {
                if let Some(arguments) = merge_submissions(terminal_tool, &submissions) {
                    merged.arguments = arguments;
                } else if conflict_retried || !time_left() {
                    tracing::warn!(
                        "model called {} several times in one reply; none is accepted",
                        terminal_tool.name
                    );
                    return Ok(AgentRun {
                        final_call: None,
                        transcript_len: messages.len(),
                        tool_calls,
                        stopped: StopReason::NoTerminalCall,
                        repaired: repaired || conflict_retried,
                    });
                } else {
                    conflict_retried = true;
                    let note = serde_json::json!({"error": format!(
                        "not accepted: `{0}` was called more than once in one reply with different arguments. Call `{0}` exactly once.",
                        terminal_tool.name
                    )})
                    .to_string();
                    for other in &msg.tool_calls {
                        let note = if other.name == terminal_tool.name {
                            note.clone()
                        } else {
                            r#"{"error":"not executed: resubmit the terminal call"}"#.to_string()
                        };
                        messages.push(ChatMessage::tool(
                            other.id.clone(),
                            other.name.clone(),
                            note,
                        ));
                    }
                    continue;
                }
            }
            let c = &merged;
            let Some(mut m) = repair_msg(c, repaired) else {
                return Ok(AgentRun {
                    final_call: Some(merged),
                    transcript_len: messages.len(),
                    tool_calls,
                    stopped: StopReason::Terminal,
                    repaired: repaired || conflict_retried,
                });
            };
            if submissions.len() > 1 {
                m.push_str(". Submit everything from this reply again, in one call");
            }
            repaired = true;
            messages.push(ChatMessage::tool(
                c.id.clone(),
                c.name.clone(),
                serde_json::json!({"error": m}).to_string(),
            ));
            // answer the sibling tool calls so the transcript stays valid,
            // then let the model resubmit
            for other in msg.tool_calls.iter().filter(|o| o.id != c.id) {
                messages.push(ChatMessage::tool(
                    other.id.clone(),
                    other.name.clone(),
                    r#"{"error":"not executed: resubmit the terminal call"}"#.to_string(),
                ));
            }
            continue;
        }

        // After the budget notice no further tool calls are executed. A model
        // that answers a tool-budget notice with more tool calls gets one
        // last reminder while time remains; anything else ends the loop.
        if budget_notice_sent {
            let names: Vec<&str> = msg.tool_calls.iter().map(|c| c.name.as_str()).collect();
            tracing::warn!(
                "model answered the budget notice with {} instead of {}",
                names.join(", "),
                terminal_tool.name
            );
            if budget_stop == StopReason::ToolBudget && !budget_reminded && time_left() {
                budget_reminded = true;
                let note = serde_json::json!({"error": format!(
                    "not executed: tool budget exhausted; call {} now with what you have",
                    terminal_tool.name
                )})
                .to_string();
                for c in &msg.tool_calls {
                    messages.push(ChatMessage::tool(
                        c.id.clone(),
                        c.name.clone(),
                        note.clone(),
                    ));
                }
                continue;
            }
            return Ok(AgentRun {
                final_call: None,
                transcript_len: messages.len(),
                tool_calls,
                stopped: budget_stop,
                repaired,
            });
        }

        // cap the batch at the remaining tool budget; skipped calls still get
        // tool results so the transcript stays valid for the API
        let remaining = budget.max_tool_calls.saturating_sub(tool_calls) as usize;
        let (exec, skipped) = msg.tool_calls.split_at(remaining.min(msg.tool_calls.len()));
        let effective_soft = soft_deadline(slowest_reply);
        let tool_limit = soft_left(effective_soft);
        if tool_limit.is_zero() || start.elapsed() >= effective_soft {
            // A successful late turn can return tool calls after the soft or
            // hard deadline. Running them could spend the reserve meant for
            // the wrap-up turn, so account for the batch without starting
            // more work and send the budget notice on the next iteration.
            for c in &msg.tool_calls {
                messages.push(ChatMessage::tool(
                    c.id.clone(),
                    c.name.clone(),
                    r#"{"error":"not executed: time budget"}"#.to_string(),
                ));
            }
            tool_calls += exec.len() as u32;
            continue;
        }
        let (results, timed_out) = run_tool_calls_bounded(toolbox, exec, tool_limit).await;
        tool_calls += exec.len() as u32;
        for (id, name, res) in results {
            messages.push(ChatMessage::tool(id, name, res));
        }
        for c in skipped {
            messages.push(ChatMessage::tool(
                c.id.clone(),
                c.name.clone(),
                r#"{"error":"not executed: budget"}"#.to_string(),
            ));
        }
        if timed_out {
            tracing::warn!("tool batch hit the soft deadline; requesting wrap-up");
            budget_notice_sent = true;
            budget_stop = StopReason::TimeBudget;
            soft_timed_out = true;
            messages.push(wrap_up(&terminal_tool.name));
        }
    }
}
