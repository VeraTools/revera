# Changelog

## v0.19.0

- When a finding is resolved, Revera edits its inline comment to say so and folds the original text. The thread itself stays unresolved, and no new permission is needed.
- When a model sends several answers in one reply, Revera no longer drops all but the first. Findings are joined; conflicting verdicts are asked for again.
- Delegated reviews report worker results that were cut off and questions that were skipped, and check findings that did not fit the lead's prompt.
- Revera stops before the review when GitHub cannot say which account the token belongs to, instead of posting a second summary.
- Vera 3.2.0: C++ and Lua functions declared outside their class or table can be looked up by name, and files with the usual names for keys and credentials are no longer indexed. Repositories with C++, Lua or Luau files get one full index rebuild. See [Vera's release notes](https://github.com/VeraTools/vera/blob/master/docs/whats-new.md#v320).

## v0.18.4

Security release. Anyone who runs the self-hosted server should upgrade. The Action and the CLI get the second and third fix.

- Server: a repository's own `revera.yaml` can no longer choose the program that runs as Vera, use the server's keys with another provider, read server files, or insert server environment values into prompts and comments. **Behaviour change:** a repository that uses its own provider needs the same host and `api_key_env` in the server's configuration, and `${VAR}` works only where the server's configuration uses it. See [per-repository configuration](docs/server.md#per-repository-configuration).
- A pull request can no longer hide its changes from the review with `.gitattributes` or `.gitmodules`. These settings now come from the base branch, or are ignored with git older than 2.41.
- A Vera index that is committed to the repository is rebuilt instead of trusted.
- Server: administrators are tied to their GitHub account when they next sign in, so a login that is given up in a rename no longer carries access. Signing out ends every session of the account, also after a rename. Remove administrators who renamed their account before this upgrade, then add the new login.
- Server: accounts that are not approved can no longer keep the repository list from updating.

## v0.18.3

- Model presets can be set per repository: choose **Model preset** in **Repositories**, for one repository or several at once. A preset named in a comment or picked for a single review still wins. Before going back to an earlier version, set these to Default; older versions don't start with the setting. See [model presets](docs/server.md#model-presets).
- Dashboard: the top bar shows the running Revera version on every page and links to its release notes.

## v0.18.2

- Validators that check findings in the same file now reuse its cached diff and system prompt, which lowers token cost on reviews with several findings per file. The first validator of a file starts a few seconds before the others.

## v0.18.1

- `openai-responses`: the system prompt, including repository guidance, is cached again on GPT-6.2 and later. OpenAI moved `instructions` outside the cached part of the prompt in those models, so Revera now sends it as a `developer` message at the start of `input`. Other models keep `instructions`, because some servers reject or ignore `developer` messages.

## v0.18.0

- Model presets: save more than one set of models under `model_presets` and choose between them. Select one with `--model-preset`, the Action's `model-preset` input, a PR comment such as `@your-app strong` or `@your-app review deep strong`, or in the dashboard. **Settings → Models** edits presets and sets which one reviews use by default. Existing configurations are unaffected. To go back to an earlier version, first set the default to Primary and remove `model_presets`; older versions reject both settings. See [model presets](docs/configuration.md#model_presets).
- Dashboard: switching off **Use a different validator** right after adding one now removes it. Before, the switch showed off but the new validator stayed in the configuration.

## v0.17.0

- **Behaviour change:** a review in which every model call fails, such as with a wrong API key, now fails. Before, it was `partial`: the Action step passed under the default `fail-on: failed` and the App's check was neutral. Now the report status is `failed`, the CLI exits `1`, the Action step fails and the App's check concludes `failure`. The summary and report say why. A review stays `partial` when at least one model call succeeded or it needed none. Findings from earlier reviews are kept, and the next run reviews again. To keep the Action step from failing, set `fail-on: never`; this also covers every other review failure.
- CLI config errors include the cause, such as the unknown field and the fields it could be.
- A review stopped by a failed model call says why in the summary and the report (authentication, model or endpoint not found, connection, timeout, rate limit, quota) with a next step, instead of `ProviderError`.
- Repeated dry runs list the findings still open from earlier runs instead of only counting them.
- A local `revera review` prints each accepted finding in full: what is wrong, when it happens and the suggested remedy. Before, the terminal showed only titles.
- `--out` is checked before the review starts, so an unusable path no longer costs a finished review.
- Paths with spaces are read correctly for deleted, binary and mode-only changes.
- When `api_key_env` or `github.token_env` is not a valid variable name, such as a pasted `sk-...` key, `doctor` and errors no longer print it. Errors about a `${VAR}` setting quote the placeholder, not its value.
- Binary files and mode-only changes are listed as not checked, also when an identical review is reused. The review status is unchanged.
- When one file has a diff larger than `review.max_diff_bytes`, validators receive the hunks around the cited lines instead of the whole file diff. Smaller diffs are sent as before.
- When a diff exceeds `review.max_diff_bytes`, deleted files are omitted before surviving ones. Lockfiles and generated files still have the lowest priority.
- The Action and the Docker image install [Vera 3.1.0](https://github.com/VeraTools/Vera/releases/tag/v3.1.0). Repositories with `.rst` files get one full index rebuild on their next review.

## v0.16.1

- The dashboard no longer sends administrators back to setup when a server that has already completed a review is restarted or reconfigured while a model connection test is stale or failing, for example while a provider is out of quota.
- Turning **Use a different validator** off and on again keeps the validator's route instead of discarding it.
- The fixer and the independent verifier receive each finding's ID with the finding, instead of having to match a separate list of IDs by position.
- Review pages in the dashboard no longer show the GitHub comment's coding-agent section as raw HTML tags; the page has its own buttons for it.

## v0.16.0

- Validators receive the code at a finding's cited locations up front and make at most 12 tool calls, set by the new `budget.validator_max_tool_calls`. A validator that runs out without decisive evidence reports `uncertain`. In paired runs, validation used about 40% fewer requests and prompt tokens and took about a quarter less time, with no measurable loss of quality; see [the evaluation](docs/evaluation.md#bounded-validator-2026-12-25). To restore the earlier limit, set it to the value of `budget.agent_max_tool_calls`. Rechecks of earlier findings keep the full budget.
- Existing reviews are not reused after the upgrade because the validator limit is part of the review fingerprint.
- `eval/frozen.py` accepts the PR title and description, so replayed validators see the same intent as a normal review.

## v0.15.0

- Before upgrading, rename playbook skills named `general`, `other`, `data` or `cross-file`. These names are now reserved.
- Before upgrading, write literal values for boolean and number settings. `${VAR}` now expands only in string values, so `vera.enabled: ${USE_VERA}` or `budget.retries: ${RETRIES}` no longer loads.
- Reviews handle diff lines that look like file headers, validate inline ranges within a single hunk, and preserve recheck identity across GitHub summary updates. Delegated reviews retain usable results when a repair request fails.
- Model clients reuse connections, bound responses and account for failed or cancelled requests. Vera and sandbox subprocesses receive a narrower environment. Credentials are redacted from logs, state and reports.
- The App recovers interrupted checks, handles stale pull events, and rechecks fix permissions and test policy before delivery. Dashboard updates preserve unrelated settings and refresh after missed events.
- The Action supports Linux arm64 runners and separates architecture-specific caches. Release builds strip symbols and use thin LTO.
- The Action and container install Vera 3.0.1 (was 3.0.0). It keeps each embedding request under a size limit, so repositories with many long functions no longer lose semantic search to repeated rate-limit errors.
- The offline scorer now requires line overlap and a keyword match when keywords are specified, and counts each additional valid defect once. Re-score earlier reports before comparing results.

## v0.14.0

- The Action and container image now install Vera 3.0.0 (was 2.6.0), which retires `sqlite-vec` dual storage in favor of authoritative flat SIMD vector files (index format v3), hardens ORT extraction and wrapper locking, tightens origin-bound credentials and MCP workspace roots, and improves parsing, discovery, indexing, and retrieval reliability. Existing cached indexes rebuild automatically on format mismatch.
- Updated `rust-embed` to 8.14.0, `webpki-root-certs` to 1.0.12, and `softprops/action-gh-release` to 3.0.6.
- Dashboard `ConfigDocument.replace()` now clears stashed API embedding tuning; finding deduplication compares unique normalized title tokens cleanly; `scripts/test-verify-release-report.sh` is now executable; and `web/scripts/browser-check.mjs` locates the tuning comment key by name.

## v0.13.0

- The Action and container install Vera 2.6.0. New dashboard retrieval configurations use Blink Code, a smaller on-device embedding model. Set `vera.backend: blink-code` to switch. Existing `local` and implicit YAML backends keep Potion Code. Switching models rebuilds the index.
- Reviews with no investigation time left stay partial and cannot be reused as clean results. Repeated words in a title no longer make two distinct findings merge in one scout order.
- Revera bounds Vera subprocess output, retains fallback notices even in long diagnostics, and rejects unrecognized search responses. File reads apply exclusions to resolved paths. The Action avoids following report symlinks and reading cache metadata from the checkout to detect updates.
- The container and Action share the Linux Vera installer with architecture and checksum checks. Updated Rust dependencies, CI tools and the dashboard, including URL-backed filters.

## v0.12.6

- The Action and the container image now install Vera 2.5.0 (was 2.4.1), which refuses to overwrite an existing usable index unless `--replace` is passed.
- Vera index and update errors now show the subcommand and actual failure or timeout (without the `--exclude` flag list crowding out the cause), note when partial embeddings were saved to `.vera.resume` on timeout, and sanitize retrieval notices in the PR summary comment. Existing `.vera` indexes without `.revera/vera-cache.json` metadata and indexes whose `vera update` reports an incompatible format or provider are rebuilt via `vera index`, unhealthy indexes are discarded for rebuild on the next fresh review (leaving the current run lexical-only), and transient update failures or health-probe timeouts keep the warm index intact.
- OpenAI Responses requests recover from `invalid_encrypted_content` 400 errors on load-balanced multi-key endpoints by retrying the request without echoed encrypted reasoning items.
- Provider transport now retries dropped or truncated HTTP response streams up to the configured retry limit, and route fallback handles HTTP 402 as well as gateway-wrapped HTTP 400 errors carrying upstream auth, quota, usage-policy, not-found, or rate-limit statuses.
- Server jobs retry blobless `git checkout` up to three times (clearing stale checkout locks between attempts), and `submit_verdict` / `submit_findings` accept JSON-encoded string arrays or single strings for `counterevidence_checked`.
- Replaced `chrono` with `time` (`RUSTSEC-2026-0543`) and refreshed repository documentation.

## v0.12.5

- The dashboard's External PRs settings now have their own **External** tab in Settings. They were previously shown below every settings tab. The **External PR settings** link in Reviews opens that tab.

## v0.12.4

- Server reviews try each download from GitHub up to three times before failing. Failed reviews now leave a failed check and a pull request comment with the reason, a link to the review, and instructions to try again, even when downloading the code fails. Failed review requests also get a confused reaction on the requesting comment.

## v0.12.3

- A model reply still in flight when an investigation reaches its soft time limit is now awaited for up to half of the remaining reserve before Revera gives up on it, so slow turns are used instead of being cancelled. The wrap-up turn keeps at least half of the reserve, and never less than 20 seconds; with 20 seconds or less left, the reply is dropped as before. A request that fails during that wait still leads to the wrap-up.

## v0.12.2

- The Action and the container image now install Vera 2.4.1 (was 2.1.4). Vera 2.4.1 splits an embedding batch that a provider rejects as over its per-request token quota, where earlier versions retried it until the index failed. This happened with `qwen/qwen3-embedding-8b` served by Nebius on repositories with large functions. It also recovers more C and C++ code that the parser previously missed.
- Building the Vera index may use at most half of the investigation time, so a slow first build no longer takes the whole run. The server keeps the finished embeddings of an interrupted build (`.vera.resume`) when it resets the workspace, so the next review continues the build instead of starting over.

## v0.12.1

- A provider request that times out while its response body is still arriving (for example behind a proxy that sends headers and keepalive bytes early) now counts as a timeout: it is retried and falls back with reason `timeout`, instead of failing as a malformed empty response.
- `vera.reranker` accepts `candidates` (default `20`) and `max_doc_chars` (default `2000`, `0` for unlimited), matching Vera 2.3.1's defaults. Revera applies both on every run (Vera 1.3.0 or later), so existing Revera Vera homes move from the previous 50 candidates of up to 4800 characters to 20 of up to 2000, cutting reranker tokens by about two thirds. Changes affect the review fingerprint but keep the index cache warm.

## v0.12.0

- Model routes accept `timeout_secs` for provider requests, still bounded by agent and run deadlines. The default rises from the previous fixed 120 seconds to 300 seconds; fix agents and fallbacks keep their configured values, and the dashboard embedding test uses `vera.embedding.timeout_secs`. The timeout is part of the review fingerprint.
- Raise built-in budgets to 50 tool calls / 900 seconds per agent and 300 requests / 1800 seconds per run, output tokens to 16000, scout calls to 30, and worker limits to 24 calls / 360 seconds. The budget change alters the review fingerprint, so the first review after upgrading does not reuse an earlier identical-head review.

## v0.11.0

- Provider clients remember successful temperature, token-limit field and cache-hint compatibility retries; reasoning fallbacks stay per request.
- Reviews follow a built-in **reviewer playbook**: a method (work out the
  intent, list every changed behavior, check what removed lines guaranteed
  and which inputs break each changed line, check each behavior against the
  defect classes, keep going after the first finding, and report every
  arguable defect for the validator to settle), what counts as a defect, severity and
  evidence rules, and twelve defect-class skills (logic, contracts, state,
  errors, concurrency, security, filesystem, subprocess, resources, config,
  tests and docs). The investigator prompt no longer tells the model to keep
  its search small or to skip documentation defects.
- Operators can override the playbook: `revera review --playbook-dir <DIR>`
  (with `--event`, the directory must be outside the checkout), or the App's
  new **Playbook** page, which edits, resets, disables and adds skills for
  every review the server runs. The playbook is part of the review identity,
  so an edit triggers a fresh review instead of reusing an old result.
- Each finding has a `category` (its defect class), shown in the dashboard.
  The validator gets that class's checklist with the candidate.
- `deep` reviews now run five independent passes, each focused on different
  defect classes, instead of one pass with larger budgets. Each pass gets the
  normal per-agent budget; the run gets three times the requests and twice
  the time (at most 50 minutes). `panel.focuses` accepts `general` or
  comma-separated skill names; `cross-file` and `data` still work.
- A final check removes a new finding that repeats another one or one already
  posted on the pull request under different wording, so one defect no longer
  gets two inline comments. It can only remove findings, and any error keeps
  them all.
- The delegated strategy's workers and synthesis step now get repository
  guidance, the list of already reported findings and `read_skill`.
- A finding submitted without a title gets one from its claim instead of
  being dropped.
- Accepted findings below `review.inline_min_severity` (default `medium`)
  are listed in the summary instead of posted inline; set it to `low` to post
  low findings inline as before. They do not block reuse of a finished
  review.
- The validator sees the PR title and description as untrusted context and
  rejects a finding when the flagged behavior change is the stated goal. The
  stated intent never excuses a security weakness or a broken contract the
  description does not mention. A malformed verdict gets one corrected
  resubmission, and a verdict without a rationale counts as uncertain.
- A reviewer running out of time is asked to submit while one more reply
  still fits, instead of being cut off mid-request and losing everything it
  found. Ordinary turns stop at a soft deadline that keeps a reserve for a
  low-effort wrap-up turn, and every request and tool batch stays inside the
  hard budget. When its time or tool budget ends, it is asked to list the changed
  code it did not reach, so the review reports partial coverage instead of
  looking complete. That list no longer includes things no reviewer here can
  do, such as running tests or checking other platforms.
- `eval/real` is a held-out set of real bugs mined from 13 open-source
  repositories (contributed in #69); the scorer matches findings to defects
  by maximum bipartite matching and inline comments by finding id.
- `eval/prs` scores reviews of nine real pull requests against defects
  other reviewers reported and the authors confirmed. It is a small smoke
  set; release numbers come from `eval/real` (see `docs/evaluation.md`).
- The App handles a pull request whose base branch changes: running and
  queued reviews for the old base are cancelled, auto mode reviews against the
  new base, mention mode re-queues only a review someone asked for, and the
  Pull requests page shows the old review as outdated. New commits on the base
  branch do not count as a change. Publication is skipped if the base branch
  changed while the review ran.
- Fixed races between the background check and webhooks: an older pull
  request listing no longer replaces newer webhook data, a stale background
  job no longer replaces a newer one or repeats a finished review, a pull
  request closed while a review was being queued stays closed, and check
  recovery no longer cancels a check that just started.

## v0.10.2

- `anthropic` routes use adaptive thinking (`thinking: {type: adaptive}` with
  `output_config.effort`) by default. Claude 4.7 and newer models, including
  Haiku 5.5, reject thinking budgets, so each request was rejected and
  retried several times and ended up without the configured effort. Older
  models that lack adaptive thinking switch to a thinking budget after one
  rejected request, and an explicit `reasoning.budget_tokens` still selects
  budget thinking. In adaptive mode `max_output_tokens` caps thinking plus
  the answer.

## v0.10.1

- `revera serve` no longer slows down the longer it runs. Every GitHub App
  token it minted stayed in the redaction list forever, and each redaction
  copied and scanned that whole list, so after a few days a reconcile pass
  took many minutes. Short-lived tokens are now forgotten an hour after they
  expire, and redaction uses one precompiled matcher that also masks
  overlapping secrets completely.
- Signing in to the dashboard no longer waits for a reconcile pass, which
  could outlast a proxy's timeout and leave the sign-in page loading. Only a
  server with no known App installation still waits, at most 15 seconds and
  sharing one pass across sign-ins, so a first sign-in can go straight to
  installing the App. A pass
  that runs longer than the reconcile interval no longer starts the next one
  straight away, and unchanged repositories no longer rewrite `seen.json`.

## v0.10.0

- The dashboard has a **Pull requests** page listing open PRs across your
  repositories with their Revera review state: not reviewed, new commits since
  the last review, reviewing, findings, clean, partial or failed. Filter by
  repository and state, then review (with a mode), fix findings or cancel a
  running review from the list. A PR's page shows its description and the
  whole GitHub conversation, with review threads nested under their review
  and resolved threads and Revera's own comments collapsed, next to its
  Revera reviews, job history and fix requests. Findings still open from
  earlier reviews count toward a PR's findings and can be fixed from there.
- Repository guidance can use `AGENTS.md` and `CLAUDE.md` (after `REVIEW.md`)
  and a new `skills` level that lists the repository's agent skills
  (`.agents/skills`, `.claude/skills`, `.opencode/skills`) for the reviewer
  to open with `read_skill`. Everything is read from the base commit.
  Validators now see the same guidance as the investigator. Guidance stays
  `off` by default.
- `review.notes` and `revera review --notes-file` add operator review notes
  (with `--event`, the file must be outside the checkout); `--guidance`
  overrides the level. In the App, **Repositories → Review
  guidance** sets the level and notes per repository and previews which files
  and skills a review would read.
- A PR whose diff is empty finishes without model calls and resolves earlier
  findings; a diff made only of policy-excluded files is reported partial.
- The review summary lists findings outside the diff once, in their own
  section, and fix instructions omit empty `Trigger:`/`Impact:` lines.
- The container image runs Revera under `tini`, and Git maintenance no longer
  detaches, so finished Git processes no longer pile up as zombies.

## v0.9.0

- The GitHub App no longer indexes on every push. Reviews update their own
  index, and in mention mode a newly opened, reopened or ready PR warms the
  default-branch index. Default-branch push indexing is now off by default;
  turn it on in **Settings → Review → Index default-branch pushes**. When on,
  pushes to other branches or tags no longer re-index an unchanged default
  branch every ten minutes.
- Jobs recover from a stale Git `index.lock` or `HEAD.lock` left by an
  interrupted checkout, instead of failing every later job for that repository.
- Security: update `rustls-webpki`, `webpki-root-certs` and `ctutils` for
  RUSTSEC-2026-0382, RUSTSEC-2026-0383 and RUSTSEC-2026-0385.

## v0.8.3

- Fix instructions show single-line evidence as `file:line`. Evidence for
  findings carried from earlier reviews no longer reads `file:4-0`.

## v0.8.2

- Findings that are still open from an earlier review stay actionable. When a
  later push leaves an earlier finding unfixed, the summary still includes
  **Fix with your coding agent** and the fix offer, listing those findings
  under "Still open from earlier reviews" with a note that line numbers may
  have moved. `@app fix`, the dashboard and the Checks button can fix them, and
  the review page shows them as a separate group. They are not counted as new
  accepted findings and are not posted again.
- Repeating `@app fix` when a fix for the same findings already exists now
  replies with its status and a dashboard link instead of only reacting.

## v0.8.1

- Setup shows a separate connection result for the investigator, the validator
  and, when API retrieval is on, the embedding model. **Finish setup** needs
  every tested connection to pass, and a failed embedding test explains how to
  fix it or turn retrieval off. Reloading `/setup` after the App is created now
  works, and signed-in administrators can open Settings from setup to repair a
  saved configuration. Thanks to @cam-cc.
- Fix requests: replies to `@app fix` read "awaiting confirmation" instead of
  internal state names. Draft PRs and commits are titled after the finding
  (`Fix: <title>`, or `Fix <n> Revera findings` for several), and the PR body
  lists findings with their severity. The
  fix history records the requester's permission check separately from the
  confirmation.
- Fix sandbox on SELinux hosts: when the probe fails because bubblewrap cannot
  make its root read-only, the reason now points to the fix. For Podman, run the
  container with the `container_engine_t` label; see
  [Sandbox runtime and test tools](docs/server.md#sandbox-runtime-and-test-tools).

## v0.8.0

Existing setups keep working without changes. Fix execution and external PR
tracking are off by default, and no new GitHub permission is needed for
reviews. See [Older upgrades (0.7.0 to 0.13.0)](docs/server.md#older-upgrades-070-to-0130).

- Connected accounts: the Repositories page lists every installation of your
  GitHub App with its status (allowed, awaiting approval, permission update
  required, suspended, not installed). Administrators approve or revoke owners
  there; revoking cancels that owner's work and removes its repositories.
  Approvals follow GitHub account IDs, so renames keep working. Installation
  changes refresh through webhooks, and new installations return to this page.
- Setup asks who can install the App (only your account, or any account) and
  whether to request Contents write for publishing approved fixes. Both
  default to the previous behavior. Unapproved owners never get jobs, and their
  repository names are not shown.
- External reviews: paste an open public PR URL under **Reviews → Review PR
  URL** to review it privately, without installing the App there. Nothing is
  posted to GitHub, only the server's configuration is used, and no GitHub
  token reaches the review. You can also track your own open public PRs
  (off by default) so each new push is reviewed.
- Review details show only accepted findings, with evidence, links to the
  reviewed lines and a "may be outdated" label when the PR has changed.
  Rejected and uncertain candidates move behind **Show diagnostics**.
- Copy or download instructions for your coding agent, per finding or for the
  whole review. Complete GitHub summaries with findings include a collapsed
  **Fix with your coding agent** section. The summary's count of accepted
  findings matches the dashboard.
- Small, exact replacements checked by the validator appear as GitHub
  suggested changes. Revera only suggests them when the lines match the
  reviewed commit exactly and sit inside the PR's changes.
- Opt-in fixes for the GitHub App. A fixer model edits a snapshot of the PR in
  a bubblewrap sandbox without a GitHub token; Rust checks the patch, an
  optional test command runs without network, and a separate verifier model
  checks each finding. Request fixes from the dashboard, the summary link, the
  **Fix with Revera** check button or `@<app> fix`. Results are previews you
  can download; publishing as a draft PR or a commit to the PR branch needs
  Contents write and, by default, an administrator's approval. Revera never
  force-pushes, re-reviews what it published and reports which findings were
  resolved. Settings → Fixes and per-repository overrides control all of it.

## v0.7.0

- Quick and Deep now scale from your budget instead of using fixed limits.
  Quick halves the tool calls and time limits. Deep doubles them, up to 50
  minutes per review, and doubles the request limit. Before, a raised budget
  could make Deep shorter than a normal review. With the default budget the
  numbers barely change; Quick's per-review time goes from 420 to 450
  seconds, and Deep's request limit goes from 120 to 240. Custom `quick` and
  `deep` profiles still replace the built-ins.
- Repositories page: sort by recent activity, name, last review, open pull
  requests or review count; filter by trigger and by recent activity; select
  several repositories and change their trigger or mode, or index them, in
  one step. Rows show open PRs, the last push and a `revera.yaml` badge. The
  view is kept in the URL.
- Overview: switch between the last 24 hours and the last 7 days. It shows
  findings by severity, the median review time, the share of cached tokens,
  and each model with its own status.
- Reviews page: search by title, author, repository or PR number. Filters
  are kept in the URL, and each repository's menu links to its reviews.
- Review details: the summary is formatted instead of shown as raw Markdown.
  Finding locations link to the file at the reviewed commit. Readable timing,
  review counts and per-model usage replace the raw JSON, which is still
  available under "Raw report data".
- Settings → Budgets shows the Quick and Deep limits your current budget
  produces.
- Fixed: the Reviews page showed no jobs unless a repository, a status and a
  kind were all chosen, because the server treated unset filters as filters
  for empty values. Also fixed: the Repositories page showed an index job as
  the last review.
- Success messages disappear after a few seconds, and the sidebar remembers
  whether it is collapsed.

## v0.6.2

- The rootless Podman quickstart now prepares the data directory with
  `podman unshare chown`. The previous `sudo chown` left the container unable
  to write to it.
- New server docs: a Podman Quadlet setup, upgrade steps for each install
  method, restoring a backup, and what to do if a secret leaks. Several
  statements in the docs were corrected to match the code.
- The dashboard shows when a key saved in the dashboard overrides the same
  variable from the environment, and dashboard keys can be removed from where
  they are shown.
- Settings adds controls for reviewing PRs from forks, the largest diff size
  and using a separate validator model. The Budgets tab says which limits Quick
  and Deep change.
- Removed the Publish mode setting, which had no effect on the server.
- Web search detects `EXA_API_KEY` when it is set in the environment but not
  named in the configuration.

## v0.6.1

- The dashboard has a theme menu in the top bar: System, Light or Dark. The
  choice is saved in the browser; System follows the operating system as before.
- Settings → Models points to the Retrieval tab, where the embedding and
  reranker models are configured.

## v0.6.0

- The GitHub App accepts PR conversation commands: `@<app-slug> review`,
  `quick`, `deep`, `review standard` and `help`. Owners, members and collaborators
  can request a fresh review of the current head, including drafts.
- Repository triggers are now `mention`, `auto` and `off`, with independent
  `quick`, `standard` and `deep` review modes. The default trigger is **mention**,
  including upgrades without a trigger field. Select auto to keep automatic
  PR reviews. Legacy disabled repositories stay off; enabled ones inherit the
  default. Built-in quick and deep profiles also work in the CLI and Action,
  keep validation on and leave the configured strategy unchanged.
- The investigator now sees findings that are still open on the pull request,
  so a repeat review of the same head no longer posts a reworded duplicate.
- Existing GitHub Apps need Issues read-only access, the Issue comment event and
  installation-owner approval before mentions work. New apps request them
  during setup. See the [upgrade steps](docs/server.md#enable-mentions-on-an-existing-github-app).
- Model routes support ordered fallback models across providers and protocols.
  Eligible provider failures try the next available route; the last successful
  route stays selected for that role during the run. Reports record switches
  and per-route usage without changing the Vera index identity.
- Optional `web_search` and `web_read` tools can check external technical
  facts through Exa. Web search stays off by default. Private or unknown
  repositories require a separate trusted opt-in; queries leave the server.
  The [paired evaluation](docs/evaluation.md#opt-in-web-search) reports the
  small sample, completion gaps and source-verification limitation.
- Setup includes an optional reranker. Dashboard settings expose model
  fallbacks, default triggers and modes, a mention-command reference and web
  search. Repositories have independent Trigger and Mode controls; reviews
  show both. Overview points existing App owners to the mention-permission change.
- Release notes now come from the matching section of `CHANGELOG.md`.
  The Action has a shorter Marketplace description. Setup documentation is
  split into [GitHub App](docs/server.md), [Action](docs/action.md) and
  [CLI](docs/cli.md) guides.

## v0.5.1

- Failed or partial server indexes now wait before automatic retries: 10 minutes,
  doubling after each failure up to 24 hours. A completed index resets the wait;
  push webhooks and manual indexing still run immediately. The repository API
  reports the next retry time as `index.retry_at` while waiting.
- Server model health checks now also run on each reconciliation tick, so editing
  the configuration file by hand re-tests the changed models without a restart.

## v0.5.0

- New `revera serve` runs Revera as a self-hosted GitHub App. Install it
  once on an account or organization and it reviews pull requests in every
  selected repository, including repositories created later, with no
  workflow files or repository secrets. Each review runs the same `revera
  review` code path as the Action and shows up on the PR as a "Revera"
  check plus the usual summary and inline comments. Pushes to the default
  branch refresh the Vera index, so new PRs start from a warm index.
- The server includes a dashboard: a guided setup (create the app, sign in
  with GitHub, install, connect models), review history with findings and
  logs, per-repository on/off switches, and settings for models, keys,
  budgets and retrieval. Settings and the raw YAML edit the same file.
- A container image is published as `ghcr.io/veratools/revera` for
  `linux/amd64` and `linux/arm64`. Release binaries now include
  `aarch64-unknown-linux-musl`, and `install-revera.sh` picks the right
  one for the machine.
- `revera review --bot-login <login>` names the account that owns Revera's
  comments when the token cannot look itself up (GitHub App installation
  tokens).
- The Action installs Vera 2.1.4 by default (was 2.1.3). The first run
  after upgrading builds a fresh index.
- The Action is unchanged otherwise; see [docs/server.md](docs/server.md)
  for choosing between the two.

## v0.4.7

- The Action's display name is now "Revera PR Review", so it can be listed
  on the GitHub Marketplace ("Revera" is taken by a GitHub account). Usage is
  unchanged: `uses: VeraTools/revera@v0`.

## v0.4.6

- New PRs can start from a warm Vera index. On `push`, `schedule` and
  `workflow_dispatch` events the Action no longer fails with "unsupported
  event": it runs the new `revera index` command, which builds or refreshes
  the index without reviewing, and caches it under the branch. Add
  `push: branches: [main]` to the workflow and each new PR into `main`
  restores that index instead of building one from scratch. Pull request
  events review as before; other events fail with a clear message.
- `revera index [--config] [--profile]` builds or refreshes the Vera index
  for local use too.
- `pull_request_target` reviews no longer save the index cache. They run in
  the base branch's cache scope, so a PR-head index would have seeded the
  base branch and every other PR; they still restore the base branch's.

## v0.4.5

- The Action installs Vera 2.1.3 by default (was 2.0.1). Its `vera update`
  re-embeds files whose vectors are missing, so a restored index that lost
  its vectors recovers instead of searching by keyword only. The Action's
  index cache key includes the Vera version, so the first run after
  upgrading builds a fresh index.
- `stats.retrieval` counts searches where Vera fell back to keyword-only
  results (for example after an embedding key expired), as
  `vera+rerank (keyword-only on 2 searches)`. These used to be reported as
  plain `vera+rerank`. Vera 2.1.2 and later warn on every such fallback;
  older versions miss the case of a missing vector store.
- Release verification probes reranking with one direct
  `vera search --rerank-status` after the review, so the check no longer
  depends on the investigator choosing to call `vera_search`.
- Breaking: `models.scouts[].focus` is removed. It was accepted but never
  used; scouts always took their focus from `panel.focuses` in order.
  Configs that set it now fail with an unknown-key error.
- The skill's Action example checks out the PR head, matching the README
  quickstart.
- Dependencies updated, including serde-saphyr 2 for config parsing.

## v0.4.4

- The Action installs Vera 2.0.1 by default (was 1.4.1). The Action's index
  cache key includes the Vera version, so its first run after upgrading
  builds a fresh index. Vera 2 keeps finished embeddings when an API index
  fails, retries with backoff, and reads indexes built by 1.x.
- Embedding defaults for `vera.backend: api` are now Vera 2's own (8 / 256 /
  120 s: two 128-input requests at a time). The 0.4.3 values allowed only
  one request in flight on Vera 2; a cold index of this repository took
  60–64 s with them and 26–30 s with the new ones. Revera still sets them
  explicitly so the persistent Vera home does not keep older values.
- The index or update summary (files, chunks, embedding requests, retries,
  timeouts, elapsed time) is logged after each successful refresh.
- Vera 2's `.vera.build/`, `.vera.old/` and `.vera.resume/` directories are
  covered by the content policy like `.vera/`: excluded from the index, the
  diff and every file tool.
- Agents are told when a fifth of their tool budget remains, and once the
  budget is spent only the submission tool is offered, with one reminder
  (while at least 15 s remain) if the model still tries to research. In
  this repository's self-review, 4 of 5 runs without the early notice ended
  `partial` with nothing submitted; with it, 2 of 2 completed.
- `check-versions.sh` also checks that every Vera pin matches the Action's
  `vera-version` default.
- Dependencies: `yoke-derive` 0.8.4 (0.8.3 was yanked), `uuid` 1.27.0,
  `taiki-e/install-action` 2.87.23.

## v0.4.3

- Fixed: reports show `retrieval: vera+rerank` when the configured reranker
  is active; earlier releases reported `vera` even though searches were
  reranked.
- With `vera.backend: api`, Revera sets Vera's embedding concurrency,
  in-flight batch size and request timeout (defaults 2 / 128 / 120 s instead
  of Vera's 8 / 16 / 60 s, which timed out on hosted endpoints and left no
  index). Override them with `vera.embedding.max_concurrent_requests`,
  `max_in_flight_inputs` and `timeout_secs`; they do not change the index
  identity.
- Release verification can require a reranked, error-free `vera_search` in
  the first run (`require_rerank`, on by default).
- The frozen-evaluation test waits up to 30 s for its mock server and fails
  clearly if it does not start.

## v0.4.2

- Public review footers now show only `role=model@effort` (and an effective
  effort when it differs); reused reviews no longer print an empty models list.
- Release verification evidence and uploaded artifacts omit endpoints.
- Workflows read model and embedding endpoints and keys from the
  `REVERA_MODEL_*` and `REVERA_EMBEDDING_*` secrets.
- The release workflow serializes runs per tag.

## v0.4.1

- Security: query values in model, embedding and reranker `base_url`s
  (for example `?key=...`) no longer appear in reports, PR comment footers,
  `revera doctor` output, provider errors or logs. Route labels keep query
  names only, request errors drop their URL, and provider and Vera error
  text drops URL queries. Earlier releases printed the full URL; keep
  keys in `api_key_env` and rotate any key that was placed in a URL.
- `release-verify.yml` installs the Vera version from `action.yml` instead of
  the Revera version.

## v0.4.0

- Prompt caching is enabled by default on supported model routes, with
  provider-compatible hints, retry without rejected hints and cached-token
  usage in the ledger. Validator-owned remedies are the only fixes rendered
  in reports and comments; prompts now describe the tools actually available,
  including lexical-only fallback when Vera retrieval is unavailable.
  Identical completed reviews can be reused and are reported with
  `stats.validation: "reused"`.
- Added base-commit review guidance (`off` by default); evaluation found no
  benefit so far ([details](docs/evaluation.md)). Vera index identity now
  excludes review-only settings, so reranker/model/prompt changes preserve
  the warm index; reranking fallback and retrieval coverage are reported.
- Event-mode configuration now comes from the base commit and trust checks
  precede credential resolution. Publication and state ownership fail closed;
  repository-sensitive content is excluded from model tools and diffs.
- Vera tool results are limited to tracked files at the reviewed head, like
  every other tool, so untracked working-tree files never reach a model.
  Endpoint query values (which may carry credentials) no longer enter review
  identity or prompt-cache keys. Written reports drop the investigator's
  `suggested_fix` and any fix without an accepted verdict unless validation
  is off; an evaluation-only run (`validate: false`) now reports candidates
  already tracked in state instead of dropping them.
- Replaced `serde_yaml` with `serde-saphyr`, refreshed the HTTP/TLS stack and
  added bundled Mozilla trust roots so HTTPS works on hosts without a system
  CA bundle. Minimum supported Rust was lowered to 1.89.
- CI adds pinned static analysis (`cargo-deny`, `cargo-machete`, shellcheck,
  Ruff, actionlint and zizmor) and an MSRV check. Frozen-candidate evaluation
  now pins validators and records truth scores and provenance; a first
  validator comparison kept GLM `glm-5.3-flash` as the recommended validator.
- Exact-version releases publish checksummed assets without moving the
  `vX` major tag or marking the release Latest. After a live proof is
  verified by `scripts/verify-release-report.py`, the manual promotion
  workflow (gated by a required-reviewer environment) moves `vX` through the
  Git refs API and marks the release Latest;
  see [the release sequence](CONTRIBUTING.md#releasing).

## v0.3.0

- Configuration is now minimal by default: a `models.investigator` route is
  the only required key; `review:` may be omitted (baseline strategy,
  `validate: true`, `publish: dry-run`).
- `models.validator` is optional and inherits the investigator route (fresh
  context); an explicit validator identical to the investigator produces the
  same review identity.
- Vera retrieval is opt-in: an absent `vera:` section means disabled, a
  present one means enabled unless `enabled: false`.
- Credential checks are strategy-aware: `Config::load` checks route shape
  only; `validate_for` requires keys only for the routes the effective
  strategy uses, and `doctor` reports missing keys per route with `next:`
  hints instead of failing the whole config.
- `doctor` gained `--profile`, `--strategy` and `--publish` and validates
  panel scout/focus cardinality; the fork guard now runs before credential
  checks so forked PRs get a partial "review skipped" report.
- Full documentation rewrite (`docs/configuration.md`, review strategies,
  `docs/evaluation.md`, `docs/how-it-works.md`), CONTRIBUTING and SECURITY
  pages, and release hardening (tag/commit validation, verified artifact
  packaging, composite Action pinned at 0.3.0).
