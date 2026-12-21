# Vera retrieval

See the [retrieval reference](../../../docs/configuration.md#vera) for all keys.

Lexical search over the PR head is always on. Add Vera for semantic search
and references on larger repositories. On-device backends need no API key:

```yaml
vera:
  backend: blink-code            # zero-key on-device int8 (or `local` for Potion Code)
```

Or use a hosted API backend:

```yaml
vera:
  backend: api
  embedding:
    base_url: https://api.example.com/v1
    model: your-embedding-model
    api_key_env: EMBEDDING_API_KEY
  reranker:                      # optional
    base_url: https://api.example.com/v1
    model: your-reranker-model
    api_key_env: RERANK_API_KEY
    protocol: generic            # generic | voyage
```

- Revera runs Vera with its own isolated home and ignores ambient `VERA_*` /
  embedding variables, so local Vera settings do not leak in.
- The index cache key (`revera cache-key`) covers only the embedding and
  indexing settings. Changing models, prompts, budgets, guidance or the
  reranker reuses the warm index.
- New PRs can only restore an index cached on their base branch. A
  `push: branches: [main]` trigger makes the Action run `revera index` after
  each merge, so they start warm; without it each new PR indexes from
  scratch once.
- The run report's `stats.retrieval` says what happened: `lexical-only`,
  `vera`, `vera+rerank`, `vera (rerank degraded)` or `unavailable: <reason>`.
  A suffix such as `(keyword-only on 2 searches)` or `(rerank fell back on
  1 searches)` counts searches where the embedding or reranker endpoint
  failed and Vera returned weaker results.

## External web evidence

Web search is separate from Vera and off by default. Queries go to Exa;
private or unknown repositories, including local CLI reviews, also need
trusted `allow_private: true`. See [web-search settings and privacy](../../../docs/configuration.md#web_search).
