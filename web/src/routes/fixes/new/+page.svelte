<script lang="ts">
  import { untrack } from 'svelte';
  import { page } from '$app/state';
  import { goto } from '$app/navigation';
  import { api, errorMessage } from '#lib/api';
  import type { FixPlan } from '#lib/types';
  import FixDelivery from '#lib/components/FixDelivery.svelte';
  import Notice from '#lib/components/Notice.svelte';
  import Status from '#lib/components/Status.svelte';
  let plan = $state<FixPlan>();
  let selected = $state<string[]>([]);
  const maxFindings = 100;
  let existing = $state<FixPlan['existing']>(null);
  let error = $state('');
  // Only plan-load failures reload the plan; that would discard the current selection.
  let loadFailed = $state(false);
  let busy = $state(false);
  let selectionBusy = $state(false);
  let revision = 0;
  let loadGeneration = 0;
  let selectTimer: ReturnType<typeof setTimeout> | undefined;
  const autoPublishesDraftPr = $derived(
    !!plan?.auto_publish_draft_pr &&
      plan.delivery.some((cap) => cap.mode === 'draft_pr' && cap.available),
  );
  async function load(job: string, ids?: string[]) {
    const current = ++loadGeneration;
    revision++;
    clearTimeout(selectTimer);
    selectionBusy = false;
    plan = undefined;
    existing = null;
    error = '';
    loadFailed = false;
    try {
      const next = await api.fixPlan(job, ids);
      if (current !== loadGeneration) return;
      plan = next;
      selected = next.findings.map((f) => f.id);
      existing = next.existing;
      error = '';
    } catch (cause) {
      if (current === loadGeneration) {
        error = errorMessage(cause);
        loadFailed = true;
      }
    }
  }
  $effect(() => {
    const job = page.url.searchParams.get('job');
    const ids = page.url.searchParams.get('findings');
    untrack(() => {
      if (job) void load(job, ids ? ids.split(',') : undefined);
      else {
        plan = undefined;
        loadFailed = false;
        error = 'Open Fix with Revera from a complete review.';
      }
    });
    return () => {
      clearTimeout(selectTimer);
      loadGeneration++;
      revision++;
    };
  });
  function select(id: string, checked: boolean) {
    selected = checked ? [...selected, id] : selected.filter((item) => item !== id);
    clearTimeout(selectTimer);
    const current = ++revision;
    if (!selected.length || selected.length > maxFindings) {
      existing = null;
      error = '';
      selectionBusy = false;
      return;
    }
    const targetJob = plan?.job.id;
    const nextSelected = [...selected];
    if (!targetJob) return;
    selectionBusy = true;
    selectTimer = setTimeout(() => {
      void (async () => {
        try {
          const result = await api.fixPlan(targetJob, nextSelected);
          if (current === revision) {
            existing = result.existing;
            error = '';
          }
        } catch (cause) {
          if (current === revision) error = errorMessage(cause);
        } finally {
          if (current === revision) selectionBusy = false;
        }
      })();
    }, 300);
  }
  async function generate() {
    if (!plan || !selected.length) return;
    busy = true;
    error = '';
    try {
      const { fix } = await api.requestFix(plan.job.id, selected, plan.consent_required);
      await goto(`/fixes/${fix.id}`);
    } catch (cause) {
      error = errorMessage(cause);
    } finally {
      busy = false;
    }
  }
</script>

<svelte:head><title>New fix preview · Revera</title></svelte:head>
<a class="back-link" href={plan ? `/reviews/${plan.job.id}` : '/reviews'}>← Back to review</a>
<div class="page-header">
  <div>
    <h1>Generate a fix preview</h1>
    <p>Review the scope before any model work begins.</p>
  </div>
</div>
{#if error}<Notice
    message={error}
    retry={loadFailed && page.url.searchParams.get('job')
      ? () =>
          void load(
            page.url.searchParams.get('job')!,
            page.url.searchParams.get('findings')?.split(','),
          )
      : undefined}
  />{/if}
{#if plan}<div class="detail-layout">
    <div>
      <div class="notice" role="note">
        Revera prepares a minimal patch in an isolated sandbox, checks it, and asks an independent
        verifier to inspect the result. {autoPublishesDraftPr
          ? 'Automatic draft pull request delivery is enabled for this repository. Eligible ready previews may publish as draft PRs without further approval.'
          : 'Generation does not write to GitHub. Publishing from this flow requires your approval.'}
      </div>
      <div class="section-heading">
        <div>
          <h2>{plan.job.title}</h2>
          <p>
            {plan.job.repo} ·
            <a class="text-link" href={plan.job.pr_url} target="_blank" rel="noreferrer">
              #{plan.job.pr}
            </a>
            @ <code title={plan.job.head_sha}>{plan.job.head_sha?.slice(0, 12)}</code>
          </p>
        </div>
      </div>
      <div class="section-heading">
        <h2>Findings to fix</h2>
        <span class="helper">{selected.length} selected</span>
      </div>
      {#each plan.findings as finding (finding.id)}<label class="plan-finding">
          <input
            type="checkbox"
            checked={selected.includes(finding.id)}
            onchange={(event) => select(finding.id, event.currentTarget.checked)}
          /><span>
            <span class="finding-top">
              <Status status={finding.severity} /><code>{finding.id}</code>
            </span><strong>{finding.title}</strong><span class="helper mono">
              {finding.file}:{finding.start_line}
            </span>
          </span>
        </label>{/each}
      <FixDelivery capabilities={plan.delivery} />
      {#if plan.blocked}<Notice message={plan.blocked} />{:else if existing}<div
          class="notice"
          role="note"
        >
          <span>A request already exists for these findings at this SHA.</span><a
            class="button small"
            href={`/fixes/${existing.id}`}
          >
            Open existing request
          </a>
        </div>{:else}<div class="section actions">
          <button
            class="button primary"
            disabled={busy ||
              selectionBusy ||
              !selected.length ||
              selected.length > maxFindings ||
              !plan.sandbox.available}
            onclick={generate}
          >
            {busy
              ? 'Requesting…'
              : plan.execution_enabled
                ? 'Generate preview'
                : 'Generate preview (this run only)'}
          </button>{#if !plan.execution_enabled}<a
              class="text-link helper"
              href="/settings?tab=fixes"
            >
              Enable fixes in Settings
            </a>{/if}
        </div>
        {#if !selected.length}<p class="helper">
            Select at least one finding to fix.
          </p>{:else if selected.length > maxFindings}<p class="helper">
            Select up to {maxFindings} findings to fix.
          </p>{/if}{#if !plan.execution_enabled}<p class="helper consent-note">
            One-time consent applies only to this request. Persistent execution stays off.
          </p>{/if}{/if}
    </div>
    <aside class="detail-meta">
      <h3>Run limits</h3>
      <dl>
        <div>
          <dt>Sandbox</dt>
          <dd>
            <Status
              status={plan.sandbox.available ? 'ready' : 'failed'}
              label={plan.sandbox.available ? 'Available' : 'Unavailable'}
            />{#if plan.sandbox.reason}<p class="helper">
                {plan.sandbox.reason}
              </p>{/if}{#if plan.sandbox.available && !plan.sandbox.proc}<p class="helper">
                Runs without a /proc mount.
              </p>{/if}
          </dd>
        </div>
        <div>
          <dt>Maximum model requests</dt>
          <dd>{plan.estimate.max_model_requests}</dd>
        </div>
        <div>
          <dt>Maximum runtime</dt>
          <dd>{plan.estimate.max_seconds} seconds</dd>
        </div>
        <div>
          <dt>Attempts</dt>
          <dd>{plan.estimate.attempts}</dd>
        </div>
        <div>
          <dt>Patch cap</dt>
          <dd>{plan.limits.max_files} files · {plan.limits.max_patch_kb} KB</dd>
        </div>
        <div>
          <dt>Tool calls</dt>
          <dd>{plan.limits.tool_calls}</dd>
        </div>
      </dl>
      <p class="helper">
        These are ceilings, not a price quote. Usage depends on the configured routes; no cost
        estimate is available.
      </p>
    </aside>
  </div>{:else if !error}<p class="loading" role="status">Loading fix plan…</p>{/if}

<style>
  .plan-finding {
    display: flex;
    gap: 12px;
    padding: 18px 0;
    border-bottom: 1px solid var(--border);
    cursor: pointer;
  }
  .plan-finding > span {
    display: grid;
    gap: 8px;
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .plan-finding input {
    flex-shrink: 0;
    margin-top: 4px;
  }
  strong {
    font-weight: 500;
    font-size: 13px;
  }
  .consent-note {
    margin-top: 12px;
  }
</style>
