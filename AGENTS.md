# Agent notes for this repository

Revera is a Rust PR reviewer: an investigator model proposes candidates, a
fresh-context validator re-derives each one, and deterministic Rust owns the
diff, review identity, state and publication. Keep that split.

## Invariants (do not weaken)

- Only a fresh validator verdict from the current run (or a recheck verdict)
  makes a finding publishable. `review.validate: false` is evaluation-only and
  is rejected together with `publish: comment`.
- In event mode, configuration inside the checkout is read from the base
  commit, never the PR head; trust checks run before any credential is read.
  Non-PR events only run `revera index` on the checked-out commit and never
  review or publish.
- Secrets never reach models, logs, reports, comments or state: resolve keys
  through `redact::secret_env`, send text through `redact::text`/`redact::json`,
  write files through `fsutil` (symlink-safe, atomic). `config::SENSITIVE_GLOBS`
  is the single content policy for tools and diffs.
- The Vera index identity (`VeraConfig::index_key`) covers only what changes
  indexed content. Reranker, model routes, prompts, budgets and guidance
  belong in the review fingerprint so review-only changes keep a warm cache.
- Guidance (`review.guidance`) stays `off` by default until an evaluation
  shows it helps.

## Checks

Pin workflow actions to full commit SHAs with version comments. Keep routing intermediaries out of public files.

See [CONTRIBUTING.md](CONTRIBUTING.md) for checks, live-provider prerequisites and release verification. Report skipped live checks explicitly.

The dashboard (`web/`) is embedded into the binary from `web/build`;
`VITE_MOCK=1 npm run dev` serves it against `web/src/lib/mock.ts`, which must
mirror every API route the pages call.
