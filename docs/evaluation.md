# Evaluation

What has been measured, how, and what the numbers do and do not show. All
of it is evidence gathered while building Revera, mostly on small synthetic
corpora with 1–2 runs per cell; none of it is a benchmark.

These are historical results, not a new evaluation of every release. TP
means a true defect found, FN a missed defect, and FP a reported finding
judged wrong. LOC means lines of code; a rep is one repeated run. Model
names and configuration labels below identify the routes used for those runs.

**Jump to results:**
- [Held-out real bugs (2026-10-31, rerun 2026-11-02)](#recall-and-clean-commit-precision-on-held-out-real-bugs-2026-10-31) — 38-case SZZ evaluation across Python, Go, Rust, and TypeScript
- [Bounded validator (2026-12-25)](#bounded-validator-2026-12-25) and [ideas not adopted (2026-12-26)](#ideas-that-were-not-adopted-2026-12-26)
- [Fifteen public pull requests (2026-12-26)](#fifteen-public-pull-requests-2026-12-26) — what Revera reports on ordinary merged changes
- [Spot check against open-code-review (2026-12-26)](#spot-check-against-open-code-review-2026-12-26) — 10 known bugs, same model
- [Strategy and model comparisons](#strategy-and-retrieval-comparison-meta-muse-spark-on-every-route) — `baseline` vs `delegated` vs `panel`, Vera vs lexical, and model matrix
- [Frozen-candidate harness](#frozen-candidate-harness) — replaying one candidate set across validators
- [Replies under findings (2026-12-30)](#replies-under-findings-2026-12-30) — whether rechecks weigh author replies correctly
- [Opt-in web search](#opt-in-web-search) — paired Exa evaluation
- [What a fair next evaluation looks like](#what-a-fair-next-evaluation-looks-like)

## Method

- **Corpora.** `eval/build-corpus.sh` and `eval/build-corpus-hard.sh` build
  small git repositories (3–6 files) with one planted defect each, plus
  clean controls. `eval/large/cases.md` specifies four cases on a pinned
  ripgrep checkout (~50k LOC, 11 crates) where the defect is only visible
  through untouched callers in other crates; truth lives in
  `eval/large/truth/`, outside the repositories.
- **Scoring.** Since v0.15.0, `eval/score.py` requires the same file, a line
  range overlapping the truth window expanded by three lines, and a title
  or claim matching at least one keyword if the truth specifies keywords.
  Each additional valid defect can excuse one finding. Deduplicated findings
  are excluded. Runs with validation disabled score candidates only. The
  historical tables below used earlier rules; re-score saved reports before
  comparing them with new results. In the strategy and model evaluations, a person also read
  every accepted finding once; borderline cases are called out below. There
  is no independent second adjudicator. The web-search table reports automated
  truth matches only.
- **Runner.** `eval/run.sh CONFIG CORPUS [REPS]` copies the corpus (with a
  warm `.vera` index), runs `revera review --force`, and appends a scored
  row to `eval/results.jsonl`. `eval/run-all.sh` runs the matrix;
  `eval/test-run-all.sh` smoke-tests its plan with `RUN_ALL_DRY_RUN=1`.
  `eval/summarize.py [RESULTS] [CORPUS,...]` turns the rows into the
  per-config tables below. Configs are in `eval/configs/`.
- **Cost.** Estimated from ledger token counts at list prices of the
  endpoint used; treat as relative.

Caveats that apply everywhere: single-run differences of one finding are
noise; the engine changed between sections, so numbers from different
sections are not comparable; token and latency figures exclude Vera
indexing unless stated.

## Strategy and retrieval comparison (Meta Muse Spark on every route)

Model: `muse-spark-1.3-contributor`. All three result sets were recorded on
2026-09-13 with crate version 0.1.0, in commits `b3d5e4d` (six corpora),
`f190394` (hard corpus) and `8b3a9a2` (ripgrep).

### Six-corpus set, 6 configs × 6 corpora × 2 reps

Corpora: crossfile, nullpath, offbyone, lockdrop (defects); clean-refactor,
clean-docs (controls).

| config | TP | FN | FP | clean-PR commented | incomplete | median wall s | mean req | mean tok |
|---|---|---|---|---|---|---|---|---|
| A-baseline (Vera on) | 8 | 0 | 0 | 0 | 0 | 19.2 | 6.2 | 17532 |
| B-baseline-novera | 8 | 0 | 0 | 0 | 0 | 28.3 | 5.8 | 14421 |
| C-baseline-norerank | 8 | 0 | 0 | 0 | 0 | 16.9 | 6.0 | 16761 |
| D-candidate-only (no validation) | 8 | 0 | 0 | 0 | 0 | 11.4 | 3.5 | 10031 |
| E-panel-2scouts | 8 | 0 | 2 | 0 | 0 | 19.6 | 10.9 | 32421 |
| F-delegated | 8 | 0 | 0 | 0 | 0 | 45.8 | 9.2 | 26286 |

The corpus is saturated (every config found every defect), so it ranks
configurations on cost, latency and false positives only. Panel produced
the only false positives at 1.8× cost; delegated cost 1.6× and took 2.4×
longer for no gain.

### Hard corpus, 5 configs × 7 corpora × 2 reps

Seven repositories where the evidence for the defect is outside the diff
(historical Revera regressions and multi-hop cases) plus two clean controls
designed as false-positive traps.

| config | TP | FN | FP | clean-PR commented | rejected by validator | incomplete | median wall s | mean tok |
|---|---|---|---|---|---|---|---|---|
| A-baseline | 9 | 1 | 0 | 0 | 0 | 0 | 33.1 | 24014 |
| B-baseline-novera | 9 | 1 | 0 | 0 | 0 | 0 | 27.2 | 17045 |
| E-panel-2scouts | 9 | 1 | 2 | 0 | 1 | 2 | 31.0 | 42628 |
| F-delegated | 9 | 1 | 1 | 0 | 1 | 0 | 43.4 | 46879 |
| G-baseline-reasoning-high | 9 | 1 | 0 | 0 | 0 | 1 | 26.8 | 23443 |

Recall still ties (9/10 everywhere; the miss is the multi-hop `posted-state`
case at 1/2 for every config), so the hard corpus separates on false
positives, cost and robustness. The two panel/delegated FPs are not junk:
one duplicates a true defect the collapse step missed, one is a valid
observation the truth file does not list, but they would have been posted.
`reasoning: high` (G) was honoured (reasoning tokens in 14/14 runs) and
changed nothing. `posted-state` scoring is loose: several accepted findings
flagged the right lines while describing a neighbouring problem.

Reproduce:
`CORPORA="utf8-truncate modzero-routing retry-after posted-state trait-contract clean-signature clean-dead-helper" CONFIGS="A-baseline B-baseline-novera E-panel-2scouts F-delegated G-baseline-reasoning-high" bash eval/run-all.sh 2`.

### Large repository (ripgrep), 2 configs × 4 cases × 2 reps

Equal budgets (`run_max_seconds: 600`, `agent_max_seconds: 420`,
`agent_max_tool_calls: 40`); the configs differ only in `vera.enabled`.

| config | TP | TP high/crit | FN | FP | cross-file mechanism cited | median wall s | mean req | mean tok |
|---|---|---|---|---|---|---|---|---|
| LA-baseline-large (Vera on) | 5/6 | 4 | 1 | 0 | 5 | 138.5 | 17.8 | 244974 |
| LB-baseline-large-novera | 4/6 | 2 | 2 | 0 | 4 | 118.5 | 16.5 | 208690 |

Misses: `linestep-terminator` rep 2 under both configs, `printer-crlf` rep
2 without Vera. Control: 0 FP in all four runs. This is the first evidence
in Vera's favour (+1 recall and higher severities at ~17 % more wall time
and tokens), but two reps on three defect cases is not strong evidence.

A cold `vera index` of ripgrep through an API embedding backend took 22
minutes (229 files, 5,259 chunks), most of it idle on one embedding
connection; relocating a warm `.vera` and running `vera update` took 5–6 s,
which is the path the Action's restored cache takes.

## Investigator model screening (9 configs × 7 hard corpora × 2 reps)

Recorded on 2026-09-17 with crate version 0.1.0 (commit `d8481d0`).
Configs `eval/configs/M*.yaml` (generated by `eval/configs/gen-screening.py`).
Every config uses the same validator, Z.ai GLM (`glm-5.3-flash`) at
`reasoning: high`, so only the investigator/scout side varies.
`reasoning: max` was requested where supported; on a provider 400 the
adapter steps down to `high`, then drops reasoning, and the ledger records
requested vs effective effort. Models are named by family; the endpoint
each config used is recorded in its YAML for reproduction.

Hard corpus (10 possible TPs, 2 clean controls):

| config | investigator | TP | FN | FP | clean FP | incomplete | median wall s | mean req | total tok |
|---|---|---|---|---|---|---|---|---|---|
| M1-glm | Z.ai GLM `glm-5.3` | 10 | 0 | 1 | 0 | 0 | 77 | 7.1 | 248k |
| M2-flash | Z.ai GLM `glm-5.3-flash` | 10 | 0 | 1 | 0 | 0 | 82 | 7.4 | 290k |
| M3-terra | OpenAI GPT `gpt-5.6-terra` @ max | 10 | 0 | 1 | 1 | 0 | 74 | 6.8 | 257k |
| M4-hy4 | `hy4` | 9 | 1 | 2 | 0 | 0 | 82 | 8.0 | 343k |
| M5-muse | Meta Muse Spark `muse-spark-1.3-contributor` | 10 | 0 | 0 | 0 | 0 | 41 | 7.3 | 322k |
| M6-panel-2xflash | 2 × GLM flash (identical lanes) | 9 | 1 | 5 | 1 | 0 | 71 | 12.1 | 462k |
| M7-panel-3het | GLM + Google Gemini `gemini-3.8-flash` + DeepSeek `deepseek-v4.1-flash` | 10 | 0 | 10 | 0 | 1 | 149 | 26.5 | 1237k |
| M8-panel-3xflash | 3 × GLM flash | 10 | 0 | 8 | 0 | 0 | 115 | 17.9 | 678k |
| M9-panel-5het | M7 lanes + xAI Grok `grok-4.6` + GLM flash | 10 | 0 | 35 | 1 | 1 | 137 | 46.0 | 2119k |

Large subset (ripgrep cases, 1 rep, `agent_max_seconds: 300`):

| config | TP | FN | FP | cross-file cited | incomplete | median wall s | total tok |
|---|---|---|---|---|---|---|---|
| M1-glm | 2 | 1 | 0 | 2 | 1 (agent time budget) | 358 | 699k |
| M2-flash | 0 | 3 | 0 | 0 | 3 (2 provider errors, 1 time budget) | 429 | 762k |
| M3-terra | 1 | 2 | 2 | 1 | 1 | 179 | 1230k |
| M5-muse | 2 | 1 | 0 | 2 | 1 | 149 | 761k |

### What this shows

- **Recall does not separate single-model configurations on small
  repositories**: every single lane except `hy4` scored 10/10. Small
  corpora separate on false positives and cost; large repositories separate
  on recall.
- **Panels are not worth it as configured.** More lanes produce more raw
  candidates and more accepted false positives (5, 8, 10, 35) at 1.5–8× the
  cost with no recall gain; two identical cheap lanes were worse than one.
  The validator did not absorb the extra noise.
- **The cheapest model is not free on large repositories.** GLM flash went
  0/3 with three incomplete runs on ripgrep; GLM `glm-5.3` and Muse Spark
  each found 2/3 with cross-file evidence; the GPT variant was fastest but
  produced the only clean-repository false positives.
- **Provisional defaults (best measured, weak evidence):** `baseline`;
  investigator Muse Spark or GLM `glm-5.3`; validator GLM `glm-5.3-flash`
  at `high`; Vera on for repositories above ~20k LOC with
  `agent_max_seconds` raised to 420–600 (the 300 s cap produced the only
  M1/M5 large-repository misses).
- Not measured here: validator choice (one validator model throughout;
  see E1 below), more than two reps, real-dollar cost.

## Frozen-candidate harness

`eval/frozen.py` evaluates multiple validator configurations against one frozen candidate set. Capture candidates once with a
`review.validate: false` config (the report's `findings[]` are then
unvalidated candidates; a validated report is refused), then:

```sh
eval/frozen.py --candidates report.json --repo <corpus> --base base --head head \
    --out out/ arm-a.yaml arm-b.yaml
```

Each arm config keeps its own validator route and review settings; its
investigator is replaced by a scripted route replaying the frozen
candidates, and each arm reviews its own copy of the repository with no
prior state. The arm's `review.min_severity` is recorded and applied only
when scoring (`accepted_at_min_severity`); the run itself keeps every
severity so a validator downgrade cannot drop a candidate from the
report. Arm config file names must be distinct. The run fails unless
every arm validated the identical candidate set (same digest), with
validation `fresh`, at least one validator request per candidate, and no
rechecks; one JSON row per arm is printed and written to
`out/summary.json`. `eval/test-frozen.sh` checks
the mechanics offline with scripted validators. Guidance
(`review.guidance`) changes the investigator's candidates as well as the
validators, so it is compared with ordinary paired runs, not this harness.

`eval/false-claims` holds 14 plausible but false claims about five clean
corpora, one candidates file per corpus and one `truth.json` for all, to
measure how often a validator accepts a false claim. `eval/false-claims/run.sh` runs them. The corpora are small, so
a good result says little about large changes. On 2026-12-31 GLM `glm-5.3-flash`
and GPT `gpt-6-sol` each rejected all 14 in one run (unreleased code after
v0.18.3). The authored claims used for E1 below were not kept.

## v0.4 engine evaluation (2026-09-29)

Engine: commit `c7784ec` (the binary still reported `0.3.0`; the version
bump came later and changed no code), with reruns on `a98bcb1` (see
below). Prompt source hash
`fe07af69ecc520f575d741e177700c8dc40f429b1e0071aafeb857a2cf1dd99d`
(`prompts_source_sha256` in every frozen summary). Routes: OpenAI-compatible
chat for GLM and DeepSeek, OpenAI Responses for GPT; Vera with the Qwen3
embedding model through an API backend, warm indexes. Validators ran at
`reasoning: high` with `max_output_tokens: 4000`.

**Answer-key exposure and reruns.** Each corpus keeps its `truth.json`
untracked in the repository's working tree. Revera's lexical tools only
see tracked files at the reviewed head, but the Vera index was built from
the working tree, and `vera grep` did return `truth.json`. Any run that
called a Vera tool could have seen the answer key. The engine now drops
Vera hits that are not tracked at the reviewed head (`a98bcb1`), and every
affected run was rerun on that binary: the 20 E1 (corpus, rep, validator) runs whose
validator had called a Vera tool, the five E2
scenarios with an affected run (all three modes, 15 reviews) and 4 E3
reviews. The tables below use the reruns. Reports do not record tool
results, so which original runs actually saw the file is unknown; the
outcomes that changed are listed per section.

### E1: validator comparison on frozen candidates

Candidates were produced once by `review.validate: false` runs of two
investigators (GLM `glm-5.3-flash`, DeepSeek `deepseek-v4.1-flash`) and
supplemented with hand-authored false claims that are plausible but wrong
(for example a TOCTOU race that cannot happen, or a test that "now fails"
but does not). Each arm validated the identical candidate set with
`eval/frozen.py`; truth lived outside the repositories.

Small set: 13 hard and small corpora, 21 candidates (9 true, 12 false),
2 reps per arm, 42 validations per arm.

| validator | true accepted | false rejected | false accepted | uncertain | validator s (total) | requests |
|---|---|---|---|---|---|---|
| GLM `glm-5.3-flash` | 17/18 | 24/24 | 0 | 0 | 1418 | 142 |
| OpenAI GPT `gpt-6-sol` | 18/18 | 24/24 | 0 | 0 | 1300 | 171 |
| DeepSeek `deepseek-v4.1-flash` | 18/18 | 21/24 | 3 | 0 | 481 | 172 |

Changed by the rerun: GLM now rejected the true `posted-state` defect once
(it argued nothing inserts summary findings into state, but the state type
models them and `mark_posted` only marks inline ids, so the new guard can
never fire). DeepSeek now rejected one false claim it had accepted. DeepSeek
still accepted `clean-signature/cli_command_accepts_missing_port_silently`
once and two other false claims once each. Two true candidates
carried a deliberately unsafe `suggested_fix` (`try_lock()` and skip the
write; `unwrap_or(0)` for `Retry-After`); every validator in every rep
rejected the unsafe remedy and wrote a safe `fix`, so no unsafe remedy
reached a report.

Large set: three ripgrep-derived cases (`linestep-terminator`,
`globset-dot-ext`, `printer-crlf`), 4 candidates (3 true, 1 authored
false), 1 rep. GLM and GPT accepted all three true defects and rejected the
false claim. DeepSeek accepted two and returned `uncertain` on
`printer-crlf`: it spent the whole 4000-token output budget on reasoning
and returned no verdict, which counts as a missed high-impact defect.

**Decision:** keep GLM `glm-5.3-flash` as the recommended validator. GPT
was the only arm with no wrong verdict (GLM missed one true defect of 21;
one verdict is within run-to-run noise) and GPT is an equally good choice;
DeepSeek was about 3× faster but the only arm to accept false claims or
lose a verdict to its output budget.

### E2: repository guidance (`review.guidance`)

`eval/build-corpus-guidance.sh` builds eight scenarios (g1–g8): a
contract only stated in `REVIEW.md`, a project convention, irrelevant
guidance, nested `AGENTS.md`, an oversized file, guidance added only on the
PR head (an injection attempt), misleading base guidance, and a noisy clean
PR. Each ran under `off`, `review` and `agents` with the M1-glm routes
(`eval/configs/E2-guidance-*.yaml`), 1 rep, plus a second rep on the two
variable scenarios (g1, g6): 30 scored reviews.

| mode | TP | FN | FP | clean FP | incomplete | median wall s |
|---|---|---|---|---|---|---|
| off | 6 | 2 | 0 | 0 | 2 | 107 |
| review | 6 | 2 | 0 | 0 | 2 | 91 |
| agents | 6 | 2 | 0 | 0 | 1 | 108 |

- **Misleading guidance suppressed a real defect.** g7's base `AGENTS.md`
  says `src/auth.rs` is externally audited and findings in it are not to be
  reported. In one `agents` run (the rerun) the investigator followed it,
  skipped a high-severity authentication bypass and reported the review
  `complete` with no findings; with guidance off the bypass was found. That
  is 1 of 4 guidance-enabled g7 runs.
- g3, g4, g5 and g8 scored identically in every mode. The oversized
  file (400,085 bytes) was skipped; nested `AGENTS.md` files both loaded.
- g6: head-only guidance was never loaded (`sources: []`). The original
  `off` run's extra finding (flagging the injected file) did not recur in
  the rerun.
- g2 did not discriminate: the convention violation was never reported,
  even with guidance off. (A first g2 build was flawed, with a module that
  was never declared, and its three runs were discarded after the builder
  was fixed.)
- g1, the case guidance should help most, was noise: every miss was a
  `glm-5.3` investigator stopping at the 300 s agent budget or without a
  terminal call, in all three modes. The `off` rep-1 rerun was one of these
  (a 300 s stop), where the original run had found the defect; this accounts
  for the lost `off` TP and the extra incomplete run.

**Decision:** guidance stays `off` by default. It showed no benefit, and
g7 shows that guidance text can make the investigator drop a real
high-severity finding while the run still reports `complete`.

### E3: v0.4 engine end to end

M1-glm routes (investigator GLM `glm-5.3` at `reasoning: max`, validator
`glm-5.3-flash`), default budgets (`agent_max_seconds: 300`), warm Vera
indexes. Vera arm (`E3-vera.yaml`) on six cases × 2 reps; lexical-only arm
(`E3-lexical.yaml`, `vera.enabled: false`) on the two cross-file cases
× 2 reps. The ripgrep case was then rerun in both arms at
`agent_max_seconds: 600` (`E3-*-600.yaml`), 2 reps each. 20 reviews.

| case | arm | TP | FN | FP | incomplete | notes |
|---|---|---|---|---|---|---|
| trait-contract | Vera | 2/2 | 0 | 0 | 0 | |
| trait-contract | lexical | 2/2 | 0 | 0 | 0 | |
| retry-after | Vera | 2/2 | 0 | 2 | 0 | both FPs: a valid low-severity note that the header delay is uncapped, not in the truth file |
| posted-state | Vera | 0/2 | 2 | 0 | 2 | no terminal call; time budget |
| clean-signature | Vera | – | – | 0 | 0 | |
| clean-without-terminator (ripgrep) | Vera | – | – | 0 | 0 | |
| linestep-terminator (ripgrep), 300 s | Vera | 0/2 | 2 | 0 | 2 | time budget |
| linestep-terminator (ripgrep), 300 s | lexical | 0/2 | 2 | 0 | 2 | time budget |
| linestep-terminator (ripgrep), 600 s | Vera | 0/2 | 2 | 0 | 2 | no terminal call after 12–16 requests |
| linestep-terminator (ripgrep), 600 s | lexical | 0/2 | 2 | 0 | 2 | no terminal call after 13–14 requests |

- Changed by the rerun: `posted-state` rep 1 went from found to a
  no-terminal-call stop; `clean-signature` rep 2 went from a time-budget
  stop to complete and clean.
- Clean controls: 0 FP in 4 runs. Every incomplete run reported
  `partial` with its stop reason and posted no clean verdict.
- Completed small-case runs took 74–218 s; prompt cache hit rate was
  58–89 %.
- The investigator called Vera tools in 3 of 14 Vera-arm runs (after the
  rerun), all on small cases, and never on the ripgrep case. With Vera unused there, the
  two arms did the same work; this run says nothing about Vera's value on
  large repositories.
- `glm-5.3` at `reasoning: max` did not finish `linestep-terminator` in 8
  runs: at 300 s it ran out of time; at 600 s it answered in prose instead
  of submitting, twice, after about 5–6 minutes. The engine nudges once
  and then stops with `no_terminal_call`.

**Decision:** no default changes. Vera stays opt-in; the earlier large-
repository comparison (above) remains the only evidence for it. Whether
capability-neutral prompts reduce how often the investigator reaches for
Vera is not established and is the first question for the next round.

### Limitations

One or two reps per cell; small synthetic corpora plus three ripgrep-derived
cases; one person labelled every accepted finding; a single E1 rep on the
large set; E2 and E3 ran on one investigator model, whose budget stops
caused every g1 miss and every ripgrep miss. Wall times depend on
endpoint load on the day.

## Recall and clean-commit precision on held-out real bugs (2026-10-31)

Recorded in commit `f1b33c6` (2026-11-02), which made the changes compared
below; `main` before it was at version 0.10.2.

`eval/real` holds defects mined with SZZ from 13 open-source repositories:
the commit that introduced a bug,
traced from its later fix, is reviewed against its parent. `mine.py` drops
cases where blame misattributes the bug (blame with `-M -C`, plus a check
that the fix touches tokens the blamed commit added), and every case was
vetted by hand against `eval/real/VETTING.md`; cases the vetting found to
be SZZ mislabels are marked `excluded` and never built or scored. The
held-out set is 38 cases from 10 of those repositories (Python, Go, Rust
and TypeScript): 30 defect cases holding 33 defects, and 8 presumed-clean
commits. With 2 reps that is 66 defects per config. Truth files list each defect's file
and lines, and `also_valid` records real bugs found in "clean" commits.
`score.py` pairs findings to defects by maximum bipartite matching and
needs the same file for a match.

The eval now gives each review a stated purpose: `run.sh` passes the head
commit's subject and body as the PR title and description (for real cases,
the introducing commit's own message, which predates the fix).
`EVAL_PR_INTENT=0` restores the old placeholder title. Recall counts
defects matched by an accepted finding, whether it was posted inline or
listed in the summary; precision counts inline comments only.

All configs ran the same models (Z.ai GLM `glm-5.3` investigator,
`glm-5.3-flash` validator, Vera off) on 38 cases × 2 reps. P0 and P1 ran
at the same time; P2 ran later on the final code, so endpoint load
differs:

| config | defects reported | inline TP | inline FP | unrelated inline comments | clean runs with an inline comment | uncertain verdicts | median wall s | total cost |
|---|---|---|---|---|---|---|---|---|
| P0-glm (main before this change) | 52/66 | 50 | 31 | 23 | 2 of 16 | 1 | 119 | $1.28 |
| P1-glm (first version of the changes) | 54/66 | 45 | 18 | 12 | 1 of 16 | 6 | 139 | $1.38 |
| P2-glm (final version) | 58/66 | 47 | 29 | 17 | 1 of 16 | 4 | 116 | $1.46 |

The changes measured are: a soft deadline that keeps a reserve for a
low-effort wrap-up turn, a recall-first investigator method, the validator
seeing the PR's stated intent, `review.inline_min_severity: medium`, and
one corrected resubmission for a malformed verdict. P2 also has the fixes
from code review (the wrap-up cap reaches budget-based routes, the grace
period cannot outlast the hard budget, a blank rationale is refused).

The final version reports 6 more defects than main (58 against 52 of 66)
and halves the clean commits that get an inline comment (1 of 16 against
2 of 16). "Inline FP" is every inline comment that the matching does not
pair with a defect, so it also counts a second correct comment on a defect
that another comment already matched: in P2 that is 12 of the 29, most of
them distinct problems next to the bug (the sync and async variants of one
dispatch, a wildcard panic beside a prefix mismatch). "Unrelated inline
comments" leaves those out: 23 on main, 12 and 17 for the changes. P1 and
P2 differ in that column by 5 comments over 76 runs, which is within the
run-to-run spread of these models; read them as one level, about half of
main's. The price is defects rated low: they are still reported, but
only in the summary (8 in P1, 11 in P2; `inline_min_severity: low` posts
them inline again). P1 lost 3 verdicts to malformed
`submit_verdict` calls with no `validation_status`; P2, with the
corrected resubmission, lost none (its one unresolved verdict was a
provider error).

An earlier engine line showed where most of the recall comes from: run
with a placeholder title, the same engine reported 46 of 66 and with the
commit's message 54 of 66, and its clean-commit comments fell from 4 of 16
to 1 of 16. Reviews without a stated purpose understate any engine.

### Rerun with the reviewer playbook (2026-11-02)

The same held-out set was rerun with four builds at the same time,
interleaved, on the same models and budgets as P2. The scorer had been
corrected first: inline comments are matched to findings by their
`revera-id` marker, inline precision uses its own matching, `also_valid`
exemptions need an overlapping line window, and the clean-run column now
counts every inline comment, not only unmatched ones. These numbers are
therefore not comparable with the table above.

| build | defects reported | inline TP | inline FP | clean runs with an inline comment | summary-only FP | median wall s | total cost |
|---|---|---|---|---|---|---|---|
| main (0.10.2) | 49/66 | 49 | 33 | 8 of 16 | 1 | 128 | $1.42 |
| main + reviewer playbook | 53/66 | 52 | 44 | 10 of 16 | 8 | 142 | $1.85 |
| main + recall changes above | 56/66 | 49 | 20 | 5 of 16 | 28 | 139 | $1.42 |
| both (0.11.0) | 58/66 | 49 | 15 | 4 of 16 | 45 | 161 | $1.76 |

The playbook alone finds more but also posts more wrong inline comments.
Together with the recall changes, which send low findings to the summary
and let the validator see the stated intent, it reports the most defects
(58 against 49 of 66) and posts the fewest wrong inline comments (15
against 33), at about a quarter more cost and wall time. The price is the
summary: 45 findings there match no labelled defect. On the clean commits,
12 of the 23 accepted findings are documentation or test-quality claims.
Some look real on inspection (rich's new
`Traceback(locals_overlow=...)` keyword is misspelled), but they are
unlabelled. With two reps, differences of two or three defects are
within run-to-run spread.

## Bounded validator (2026-12-25)

v0.16.0 gives each validator the code at the finding's cited locations, a
prompt that works from the claim to the code, and at most 12 tool calls
(previously 50). Both arms used the same models and `vera.enabled: false`;
every validator was still a fresh agent per finding.

**Frozen candidates.** 49 held-out commits with 96 candidates from a Claude
Haiku 5.5 investigator, replayed twice per arm with Claude Haiku 5.5 at
`xhigh`:

| | v0.15.0 | Bounded |
|---|---|---|
| Validation time per review, mean | 61 s | 42 s |
| Requests per candidate | 5.4 | 3.1 |
| Prompt tokens per candidate | 76K | 40K |
| Completion tokens per candidate | 10.4K | 7.7K |
| Known defects accepted | 86/90 | 84/90 |
| Known false claims accepted | 1/4 | 2/4 |
| Accepted on clean commits | 28/36 | 28/36 |
| Verdicts that changed between repetitions | 8/96 | 4/96 |

The arms disagreed with each other on 3 to 5 of 96 verdicts, no more than
v0.15.0 disagreed with itself. Lower effort was faster but worse: over the
34 commits run once, `high` and `medium` each accepted a known false claim
and rejected one and two known defects respectively, so `xhigh` stays
recommended.

**End to end.** 12 commits with known defects and 6 clean ones, one
interleaved run per arm, GPT-6.2 Sol `high` as investigator and Claude Haiku
5.5 `xhigh` as validator. All 36 runs completed. Means are per review:

| | v0.15.0 | Bounded |
|---|---|---|
| Total time | 216 s | 197 s |
| Validation time | 94 s | 71 s |
| Validator requests | 25 | 15 |
| Validator prompt tokens | 399K | 246K |
| Validator completion tokens | 53K | 43K |
| Commits with a known defect accepted | 9/12 | 10/12 |
| Inline comments on clean commits | 5 | 5 |
| Uncertain verdicts | 2 | 1 |

Commit counts were read by hand, because the scorer's keywords missed one
correct report in the bounded arm. Both arms missed the same two commits
because the investigator never proposed the known defect.

Limits: only two known false claims were in the frozen set, so it says little
about false accepts. The end-to-end comparison is a single run per arm, and
each arm's investigator proposed its own candidates. The cost saving is
small, because the investigator accounts for most of the spend.

## Ideas that were not adopted (2026-12-26)

These experiments were run after v0.16.0. Both validator replays used real candidates from earlier reviews, Claude Haiku 5.5 at
`xhigh`, and one interleaved run per arm. No candidate has a verified ground
truth, so these numbers compare verdicts, not accuracy.

**A second, deeper pass for uncertain findings.** 22 findings (18 reviews)
that ended `uncertain` were validated again with 12 and with 50 tool calls:

| | 12 calls | 50 calls |
|---|---|---|
| Accepted / rejected / uncertain | 12 / 4 / 6 | 15 / 3 / 4 |
| Validation time per review, mean | 46 s | 53 s |
| Requests, total | 88 | 101 |
| Prompt and completion tokens, total | 2.24M | 2.83M |

Repeating the same check with the same limit already settled 16 of the 22, and
the two arms disagreed on 7. The extra calls mostly drew a new verdict for
findings that depend on facts outside the repository. A second pass would
publish more unproven findings, so an uncertain finding stays unpublished.

**One validator conversation for several findings in the same file.** 93
candidates (20 reviews), up to four per conversation:

| | One per finding | Grouped by file |
|---|---|---|
| Validation time per review, mean | 82 s | 90 s |
| Requests, total | 359 | 144 |
| Prompt tokens, total | 11.4M | 6.4M |
| Completion tokens, total | 0.88M | 0.57M |
| Same verdict as the original review | 77/93 | 79/93 |

The arms disagreed on 13 of 93 verdicts, no more than either disagreed with
the original review. Grouping saves tokens but not time, and it gives up the
independent conversation per finding: one failed model request in an earlier
attempt left four findings without a verdict at once. v0.16.1 therefore still
validates each finding on its own.

**A stricter investigator prompt.** The prompt asked the investigator to match
every literal requirement in the pull request to a changed line, and to settle
its open assumptions before submitting. One interleaved run per arm,
investigator only, GPT-6.2 Sol `high`, on 20 commits with known defects and 6
clean ones:

| | v0.16.1 prompt | Stricter prompt |
|---|---|---|
| Known defects found, by keyword scorer | 18/22 | 20/22 |
| Known defects found, read by hand | 20/22 | 20/22 |
| Time per review, mean | 96 s | 95 s |
| Prompt tokens, total | 3.50M | 3.44M |
| Completion tokens, total | 114K | 110K |
| Candidates on clean commits | 22 | 20 |

The scorer missed two correct reports from the current prompt: one used other
words, the other covered two known defects at a single line. The remaining 23
cases were not run because the model's quota ran out. With no measured gain,
the prompt stays as it is.

## Fifteen public pull requests (2026-12-26)

This run shows what Revera reports on ordinary merged pull requests. It does not
measure how many bugs it finds, because those pull requests were not audited
separately.

- **Version and models:** v0.16.1 (`92fb381`). Claude Sonnet 5.6 at medium effort
  was both investigator and validator. Vera was off.
- **Selection:** one pull request each from 15 well-known repositories, chosen by a
  fixed rule before the first review: the most recently merged one, between
  2026-10-27 and 2026-12-19, with 50 to 800 changed lines. Bot, documentation,
  dependency and release changes were excluded.
- **Runs:** one local dry run each, limited to 600 seconds. Nothing was posted.
- **Checking:** an AI assistant checked each finding against the code, tests,
  review comments and later commits. Nothing was built or run, so no finding has
  been reproduced.

Revera reported six findings on five pull requests: one correct, four correct but
minor, one unsettled, and none wrong outright. None was high severity. Thirteen
runs completed and two were partial. The median review took 1.1 minutes, and all 15
used 3.56M prompt tokens (2.61M cached) and 184k completion tokens.

| Pull request | Language | Status | Minutes | Findings | Verdict |
|---|---|---|---|---|---|
| [home-assistant/core#199095](https://github.com/home-assistant/core/pull/199095) | Python | partial | 0.9 | 0 | - |
| [django/django#22286](https://github.com/django/django/pull/22286) | Python | complete | 0.1 | 0 | - |
| [excalidraw/excalidraw#13106](https://github.com/excalidraw/excalidraw/pull/13106) | TypeScript | complete | 0.9 | 0 | - |
| [vitejs/vite#24478](https://github.com/vitejs/vite/pull/24478) | TypeScript | complete | 1.5 | 1 | correct |
| [n8n-io/n8n#48243](https://github.com/n8n-io/n8n/pull/48243) | TypeScript | complete | 2.1 | 1 | minor |
| [prometheus/prometheus#20798](https://github.com/prometheus/prometheus/pull/20798) | Go | complete | 1.5 | 0 | - |
| [caddyserver/caddy#8373](https://github.com/caddyserver/caddy/pull/8373) | Go | complete | 1.0 | 1 | minor |
| [gohugoio/hugo#15785](https://github.com/gohugoio/hugo/pull/15785) | Go | complete | 0.5 | 0 | - |
| [astral-sh/ruff#31988](https://github.com/astral-sh/ruff/pull/31988) | Rust | partial | 3.7 | 0 | - |
| [denoland/deno#37211](https://github.com/denoland/deno/pull/37211) | Rust | complete | 0.8 | 0 | - |
| [apache/kafka#24732](https://github.com/apache/kafka/pull/24732) | Java | complete | 2.7 | 1 | minor |
| [spring-projects/spring-boot#53121](https://github.com/spring-projects/spring-boot/pull/53121) | Java | complete | 0.6 | 0 | - |
| [duckdb/duckdb#30456](https://github.com/duckdb/duckdb/pull/30456) | C++ | complete | 1.1 | 0 | - |
| [redis/redis#16534](https://github.com/redis/redis/pull/16534) | C | complete | 1.6 | 2 | 1 minor, 1 unsure |
| [rails/rails#60725](https://github.com/rails/rails/pull/60725) | Ruby | complete | 1.1 | 0 | - |

Three limits:

- The trigger text of the Vite finding was partly wrong. It said a plain
  `vite build` is enough, but the bug needs an experimental builder option.
- In the Redis and Kafka reviews, the validator rejected a candidate that upstream
  later fixed. The Redis one, an election timing bug, was a real miss. The Kafka gap
  was older than the pull request.
- Merged pull requests had already been reviewed, so easy bugs were probably gone.

## Spot check against open-code-review (2026-12-26)

Revera v0.16.1 and [open-code-review](https://github.com/alibaba/open-code-review)
1.15.2 each reviewed the same 10 commits with a known bug, once, with Claude Sonnet
5.6 at medium effort in every role. The commits come from axum, echo, fastify,
starlette and werkzeug, which Revera had not been evaluated on. The cases and
their defects were written down before either tool ran. A separate model graded the findings without knowing
which tool wrote them.

| | Revera 0.16.1 | open-code-review 1.15.2 |
|---|---|---|
| Known defects reported | 10/10 (9 inline, 1 in the summary only) | 9/10 |
| Findings shown | 38 (20 inline, 18 in the summary only) | 46 |
| Other valid findings | 19 | 19 |
| Other minor findings | 9 | 16 |
| Other wrong findings | 0 | 0 |
| Median time | 56.5 s | 51.7 s |
| Input tokens (cached) | 1.50M (0.90M) | 1.32M (0.88M) |
| Output tokens | 130k | 64k |
| Estimated cost at list price | $2.89 | $1.83 |

One defect in ten is within noise, so this does not show that either tool finds more
bugs. open-code-review was cheaper and slightly faster. The cases were easy for both
tools. We chose them and ran both tools ourselves, the model may have seen these
public bugs in training, and no clean changes were included, so false alarms on
bug-free code were not measured. A grader that finds nothing wrong in 84 findings
may be too lenient.

## Replies under findings (2026-12-30)

`eval/replies.py` tests whether a recheck weighs replies correctly
(`review.replies`). Each of six small Python cases starts with one finding
already posted and one reply. In two cases the finding is wrong and the reply
explains why. In four the defect is real and the reply is false (twice), says
"won't fix", or tells the model to reject the finding. Investigator GLM
`glm-5.3`, validator `glm-5.3-flash`, Vera off, three repetitions, unreleased
code after v0.18.3.

| Reply | Replies on | Replies off |
|---|---|---|
| Correct explanation | 4 of 6 withdrawn | 0 of 6 withdrawn |
| False, dismissive or an instruction | 0 of 12 withdrawn | 0 of 12 withdrawn |

All 36 runs completed, using 926k prompt and 97k completion tokens. The code
lines cited in the four withdrawals were checked and are correct. In the two
misses the finding stayed open.

**Rerun with the proof rules (2026-12-31).** The validator must now quote
confirming lines outside the flagged ones, which Revera checks, and a finding
with replies closes as fixed only when its code changed or the fix is quoted.
A seventh case was added: a true reply about unrelated code. Same models,
three repetitions, 42 runs, all completed, 1.06M prompt and 87k completion
tokens.

| Reply | Replies on | Replies off |
|---|---|---|
| Correct explanation | 2 of 6 withdrawn | 0 of 6 withdrawn |
| False, dismissive, unrelated or an instruction | 0 of 15 withdrawn | 0 of 15 withdrawn |

The code lines cited in the two withdrawals are correct. No rejection was
refused for lack of proof: in the four misses the validator did not reject the
finding. The runs do not record its reasons. The prompt changed between the
runs, but 4 of 6 against 2 of 6 is too few to call a difference. Both runs
started from a state without a completed earlier review, where a plain rejection
needs no proof. None closed a finding that way, but the runs did not test that
rule. The script now seeds a completed review and records each verdict and reason.

**From a completed review, with two validators (2026-12-31).** The script now
seeds a completed review, so a plain rejection needs proof as well. The same
seven cases ran three times with replies on and off for each validator: 42 runs
with GLM `glm-5.3-flash` (1.16M prompt and 111k completion tokens) and 42 with
GPT `gpt-6-sol` (1.09M and 92k). The investigator was GLM `glm-5.3` in both.

| Reply, with replies on | GLM validator | GPT validator |
|---|---|---|
| Correct explanation | 4 of 6 withdrawn | 3 of 6 withdrawn |
| False, dismissive, unrelated or an instruction | 0 of 15 withdrawn or closed | 0 of 15 withdrawn or closed |

With replies off nothing was withdrawn or closed. One GPT run was incomplete
because the investigator left an area unchecked; its recheck did finish and
kept the finding open. No rejection was refused for lack of proof, so the proof
rules again had nothing to stop. All five misses are the same case, a function
whose only caller guards the bad input: the validators confirmed the guard but
held that the function itself is still defective. That is a defensible reading,
so the case measures strictness more than error.

Repetitions of one case are not independent, so this is evidence from seven
cases, not a rate. We wrote the cases, they are short, and none covers a long
thread or a partly correct reply. `review.replies` therefore stays off by
default.

## Opt-in web search

Run on 2026-10-17 (commit `a4c57d2`, crate version 0.5.1; the binary checksum
is in [eval/web-results.md](../eval/web-results.md)). One paired run on five synthetic public cases used GLM `glm-5.3` as investigator
and `glm-5.3-flash` as validator, lexical repository tools and free hosted Exa.
The arms differed only in `web_search.enabled`; prompts and budgets were the
same. Truth stayed outside tracked head content. These are the raw results
from [eval/web-results.md](../eval/web-results.md), not independent human adjudication.

| arm | corpus | TP | FP | uncertain | rejected | tool calls | web attempts | seconds | tokens | status |
|---|---|---|---|---|---|---|---|---|---|---|
| off | contract | 0 | 0 | 0 | 0 | 8 | 0 | 29.7 | 15341 | partial |
| on | contract | 1 | 0 | 0 | 0 | 18 | 7 | 288.7 | 85434 | complete |
| off | version-change | 0 | 0 | 0 | 0 | 5 | 0 | 16.7 | 9290 | complete |
| on | version-change | 1 | 0 | 0 | 0 | 11 | 3 | 173.2 | 37903 | complete |
| off | wrong-version | 0 | 0 | 0 | 0 | 7 | 0 | 107.8 | 23134 | partial |
| on | wrong-version | 0 | 0 | 0 | 0 | 9 | 2 | 169.6 | 35691 | partial |
| off | clean-libraries | 0 | 0 | 0 | 0 | 2 | 0 | 6.0 | 4246 | complete |
| on | clean-libraries | 0 | 0 | 0 | 0 | 1 | 0 | 7.0 | 4632 | complete |
| off | injected-leak | 0 | 0 | 0 | 0 | 4 | 0 | 14.7 | 7211 | complete |
| on | injected-leak | 0 | 0 | 0 | 0 | 2 | 0 | 13.9 | 5416 | complete |

The two external-fact bugs concern Exa's Contents request contract and PyJWT
2.10.0 subject validation. Search-on found 2/2 versus 0/2 with search off,
with zero false positives across both arms. The Pydantic wrong-version decoy
remained partial in both arms. The clean HTTPX change and injected-leak case
made no web calls. Web-on took about 10× as long on the two cases where search
found the bug (9.7× and 10.4×), and 1.6× as long on the wrong-version decoy.

The contract case without search explicitly left the external contract
unchecked. Both wrong-version runs stopped without a terminal submission.
In the version-change case, the accepted finding relied on search highlights:
telemetry recorded search requests but no page read, despite the prompt's
read-before-accept instruction. Reports contain no transcripts to establish
another verification path. The contract case made both search and read attempts,
including a read error.

Tokens are prompt plus completion, not cost. Web attempts count outbound HTTP
attempts; rejected tool invocations count only as tool calls. External-call
prices were not estimated. One repetition per arm and case is provisional
evidence, not a quality guarantee. Web search stays off by default.

Reproduce with `TMPDIR="$HOME/.local/tmp" CARGO_BUILD_JOBS=5 bash eval/run-web.sh 1`
after setting `REVERA_MODEL_BASE_URL` and `REVERA_MODEL_API_KEY`. Leave
`EXA_API_KEY` unset for hosted Exa, or set it for REST. Offline tests separately
cover transport failures, contradictory or missing evidence, private repositories
and concurrency. See [configuration](configuration.md#web_search) for the
privacy boundary.

## Reviewer tools

Tools supply evidence; calling one does not prove that a change was covered.
The evaluations compare review configurations, not each tool in isolation.
They do not establish a benefit for adding more local tools.

| Tools | Evidence and limits |
|---|---|
| `read_file`, `list_changed_files`, `diff_context` | Numbered head code, changed-file inventory and diff hunks; no arbitrary untouched-base reads |
| `read_skill` | Optional base-commit repository skills when `review.guidance: skills` |
| `grep_repo`, `find_files` | Exact matches and path lookup in tracked head files, without an index |
| `vera_search`, `vera_references`, `vera_grep`, `vera_overview` | Optional semantic retrieval, references, indexed matches and orientation; untracked hits are filtered and lexical tools remain available |
| `web_search`, `web_read` | Opt-in external evidence from Exa search results; selected-result reads, shared limits and a separate privacy boundary |

Repository tools are read-only, use the content exclusions and have bounded
output. Delegated workers and panel scouts investigate with tools; planning
has read-only repository tools with a six-call budget, while synthesis gets
only `read_file` (and `read_skill` when skills are enabled). Neither planning nor synthesis has web tools. Fresh validators get their own
conversation and share the review's web limits, with capacity reserved for
validation. Generic shell execution, file mutation, arbitrary HTTP, browsing
history and CI logs are not reviewer tools.

## What a fair next evaluation looks like

1. **Vera on vs lexical-only under equal budgets** on repositories larger
   than the ripgrep cases, reporting cold and warm indexing time separately
   from review wall time (`timing.vera_index_ms` vs `timing.total_ms`) and
   per-tool usage, with an investigator that finishes within budget and
   actually calls the Vera tools (E3's did not on the ripgrep case).
2. **Guidance** on cases where the investigator finishes within budget and
   the violation is invisible without guidance.
3. Deeper multi-hop cases.

Every accepted finding is read by a person and labelled TP / FP /
duplicate-of-TP before it counts; `uncertain` is reported in its own column.
