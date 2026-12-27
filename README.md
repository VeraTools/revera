# Revera

Revera reviews GitHub pull requests with the AI models you choose. It re-checks
every finding in a fresh conversation before posting it, and drops the ones it
cannot confirm in your code.

[![ci](https://github.com/VeraTools/revera/actions/workflows/ci.yml/badge.svg)](https://github.com/VeraTools/revera/actions/workflows/ci.yml)
[![license](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

You run it yourself, as a GitHub App, a GitHub Action or a local command. You pay
your model provider directly, and code goes only to the providers you configure.

## A real finding

In [vitejs/vite#24478](https://github.com/vitejs/vite/pull/24478), a merged
performance change, Revera pointed at `packages/vite/src/node/plugins/html.ts`,
lines 951-953:

> `vite:css-post` reads the environment value and emits the single CSS bundle, but
> `config.build.cssCodeSplit` is true, so `sharedCssChunk` is undefined. No
> `<link rel="stylesheet">` is injected and the built pages are unstyled, with no
> error. This worked before the PR.

Revera rated it low severity: it needs an experimental builder option and a
per-environment override. It was confirmed by reading the code, not by running a
build. It comes from a [run on 15 public pull requests](docs/evaluation.md#fifteen-public-pull-requests-2026-12-26),
where Revera reported six findings: one correct, four correct but minor, and one we
could not settle. Nothing was posted to those projects.

![Revera dashboard](docs/images/overview.png)

## Quick start: GitHub Action

This reviews pull requests in one repository, without a server. Pull requests from
forks are skipped unless you allow them.

1. Add `revera.yaml` to your default branch, with your provider's endpoint and
   model ID:

   ```yaml
   models:
     investigator:
       protocol: openai-chat
       base_url: https://api.example.com/v1
       api_key_env: REVIEW_API_KEY
       model: your-model-id
   ```

2. Add `REVIEW_API_KEY` under **Settings → Secrets and variables → Actions**.
3. Add `.github/workflows/revera.yml` to your default branch:

   ```yaml
   name: revera
   on: pull_request
   permissions:
     contents: read
     pull-requests: write
   jobs:
     review:
       runs-on: ubuntu-latest
       steps:
         - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
           with:
             persist-credentials: false
             fetch-depth: 0
             ref: ${{ github.event.pull_request.head.sha }}
         - uses: VeraTools/revera@v0
           env:
             REVIEW_API_KEY: ${{ secrets.REVIEW_API_KEY }}
   ```

4. Open a pull request from a branch in that repository.

Revera supports OpenAI-compatible endpoints, OpenAI Responses, Anthropic and
Google Gemini. The [Action guide](docs/action.md) covers forks, inputs and
version pinning.

## Other ways to run it

| Run it as | Choose this when | Guide |
|---|---|---|
| GitHub Action | You want reviews in one repository without a server | [Action](docs/action.md) |
| Self-hosted GitHub App | You want a dashboard, `@mention` reviews, several organizations, or private reviews of public PRs | [GitHub App](docs/server.md) |
| Local CLI | You want to review a branch before opening a PR; nothing is posted | [CLI](docs/cli.md) |

To try it locally, [install the binary](docs/cli.md#quickstart), create the same
`revera.yaml`, set `REVIEW_API_KEY`, commit your changes and run:

```sh
revera review --base origin/main
```

With the GitHub App, comment `@<app-slug> review` on a pull request. Use `quick`
or `deep` in place of `review` for a smaller or larger budget.

## How it works

1. An investigator reads the diff, searches the repository with read-only tools
   and proposes defects.
2. For each one, a validator starts a new conversation. It sees the claim but not
   the investigator's reasoning, and must establish the defect from the code.
3. Accepted findings are posted as inline comments or in one summary comment.
   Later pushes update them: fixed findings are resolved, and open ones are not
   posted again.

One model can do both jobs, or you can choose a different validator. Review models
cannot run commands or write files. If a budget or provider failure stops a
review early, Revera reports `partial` or `failed`, not a clean result.
[How it works](docs/how-it-works.md) has the details.

## How well it works

On 38 changes from open-source projects, each reviewed twice, Revera reported 58
of 66 known defects. Of its 76 inline comments, 29 were scored as false positives.
Of those 29, 12 were extra comments on a defect already matched, and 17 were
unrelated to a known defect. One of 16 runs on clean commits got an inline comment.

That run is from October 2026, with GLM-5.3 as investigator and GLM-5.3-flash as
validator. The sample is small and we ran it ourselves. A later rerun with a
corrected scorer also reported 58 of 66, but commented on 4 of 16 clean runs.
[Results, method and limits](docs/evaluation.md).

In a small December 2026 check against
[open-code-review](docs/evaluation.md#spot-check-against-open-code-review-2026-12-26)
on 10 changes with known bugs, with Claude Sonnet 5.6 in both, Revera found 10 and
open-code-review 9. That difference is within noise, and Revera cost more: about
$2.89 against $1.83.

Expect some wrong findings and some missed bugs. Keep a human reviewer.

## What it does not do

- It reports defects, not style.
- It posts to GitHub only.
- There is no hosted service. You run it and pay your model provider.

## Documentation

- [GitHub Action](docs/action.md) · [GitHub App](docs/server.md) · [Local CLI](docs/cli.md)
- [Configuration](docs/configuration.md): [separate validator and fallback models](docs/configuration.md#fallback-models), [profiles](docs/configuration.md#profiles), [semantic search with Vera](docs/configuration.md#vera)
- [How it works](docs/how-it-works.md) · [Evaluation](docs/evaluation.md)
- [Fix previews](docs/server.md#fixes-opt-in) in a sandbox (GitHub App, off by default)
- [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Changelog](CHANGELOG.md)

## License

[MIT](LICENSE)
