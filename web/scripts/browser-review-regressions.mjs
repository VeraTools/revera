import assert from 'node:assert/strict';

// Flush Svelte effects and completed mock promises without relying on a sleep.
const settle = (page) =>
  page.evaluate(
    () => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))),
  );

export async function checkReviewRegressions({ open, choose, edit }) {
  {
    const { context, page } = await open('/fixes/new?job=review-105');
    await page.getByRole('link', { name: 'Open existing request', exact: true }).waitFor();
    await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const plan = api.fixPlan;
      window.emptyPlans = 0;
      api.fixPlan = (job, ids) => {
        if (ids?.length === 0) {
          window.emptyPlans++;
          throw new Error('Invalid ID prefix');
        }
        if (window.failSelection) throw new Error('Selection failed');
        return plan(job, ids);
      };
      window.failSelection = true;
    });
    await page.getByRole('checkbox').first().uncheck();
    await page.getByText('Selection failed', { exact: true }).waitFor();
    assert.equal(
      await page.getByRole('button', { name: 'Try again', exact: true }).count(),
      0,
      'Reloading the plan would discard the selection',
    );
    await page.evaluate(() => {
      window.failSelection = false;
    });
    await page.getByRole('checkbox').first().check();
    await page.getByRole('alert').waitFor({ state: 'hidden' });
    for (const checkbox of await page.getByRole('checkbox').all()) await checkbox.uncheck();
    await settle(page);
    assert.equal(await page.evaluate(() => window.emptyPlans), 0);
    assert.equal(await page.getByRole('alert').count(), 0);
    assert.equal(
      await page.getByRole('link', { name: 'Open existing request', exact: true }).count(),
      0,
    );
    await context.close();
  }
  {
    const { context, page } = await open('/reviews');
    await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      window.originalFixes = api.fixes;
      api.fixes = async () => {
        throw new Error('Fix list unavailable');
      };
    });
    await page.getByRole('link', { name: 'Fixes', exact: true }).click();
    await page.getByText('Fix list unavailable', { exact: true }).waitFor();
    assert.equal(await page.locator('.empty-state').count(), 0);
    await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      api.fixes = window.originalFixes;
    });
    await page.getByRole('button', { name: 'Try again', exact: true }).click();
    await page.locator('tbody tr').last().waitFor();
    await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const { live } = await window.importDashboard('/src/lib/events.svelte.ts');
      window.listFixture = (await api.fixes()).fixes[0];
      window.listReplies = [];
      api.fixes = () => new Promise((resolve) => window.listReplies.push(resolve));
      live.fix = { ...window.listFixture, updated_at: 'first' };
    });
    await page.waitForFunction(() => window.listReplies.length === 1);
    await page.evaluate(async () => {
      const { live } = await window.importDashboard('/src/lib/events.svelte.ts');
      live.fix = { ...window.listFixture, updated_at: 'second' };
    });
    await page.waitForFunction(() => window.listReplies.length === 2);
    await page.evaluate(() =>
      window.listReplies[1]({ fixes: [{ ...window.listFixture, pr_title: 'Newest response' }] }),
    );
    await page.getByText('Newest response', { exact: true }).waitFor();
    await page.evaluate(() =>
      window.listReplies[0]({ fixes: [{ ...window.listFixture, pr_title: 'Old response' }] }),
    );
    await settle(page);
    assert.equal(await page.getByText('Newest response', { exact: true }).count(), 1);
    assert.equal(await page.getByText('Old response', { exact: true }).count(), 0);
    await context.close();
  }
  {
    const { context, page } = await open('/fixes/fix-ready');
    await page.getByRole('region', { name: 'Patch diff', exact: true }).waitFor();
    await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const { live } = await window.importDashboard('/src/lib/events.svelte.ts');
      const original = api.fix;
      window.fixLoads = 0;
      api.fix = (...args) => {
        window.fixLoads++;
        return original(...args);
      };
      const fix = (await original('fix-ready')).fix;
      live.fix = fix;
    });
    await page.waitForFunction(() => window.fixLoads === 1);
    await page.evaluate(async () => {
      const { live } = await window.importDashboard('/src/lib/events.svelte.ts');
      live.repos += 1;
      live.connected = !live.connected;
    });
    await settle(page);
    assert.equal(
      await page.evaluate(() => window.fixLoads),
      1,
      'Unrelated events do not reload a fix',
    );
    await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const { live } = await window.importDashboard('/src/lib/events.svelte.ts');
      const original = api.fix;
      api.fix = async (...args) => {
        const result = await original(...args);
        result.patch = 'diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n--- comment\n+++i;\n';
        return result;
      };
      live.fix = { ...live.fix };
    });
    await page.locator('.diff-file .add').filter({ hasText: '+++i;' }).waitFor();
    assert.equal(
      await page.locator('.diff-file .remove').filter({ hasText: '--- comment' }).count(),
      1,
    );
    assert.equal(await page.locator('.diff-file .add').filter({ hasText: '+++ b/x' }).count(), 0);
    const delivered = await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const settings = await api.fixSettings();
      await api.saveFixSettings({ ...settings.fixes, allow_same_branch: true });
      const { fix } = await api.fix('fix-ready');
      return (
        await api.fixAction('fix-ready', 'approve', {
          delivery: 'same_branch',
          attempt: fix.attempt,
          patch_sha256: fix.patch.sha256,
        })
      ).fix;
    });
    assert.equal(delivered.delivery.branch, 'feature/search');
    assert.equal(delivered.delivery.pr, delivered.pr);
    assert.equal(delivered.delivery.url, delivered.pr_url);
    await page.getByRole('link', { name: 'All fixes', exact: false }).evaluate((link) => {
      link.href = '/fixes/missing';
    });
    await page.getByRole('link', { name: 'All fixes', exact: false }).click();
    await page.getByText('Fix request not found.', { exact: true }).waitFor();
    assert.equal(
      await page.locator('.detail-header').count(),
      0,
      'The old fix is not displayed under another ID',
    );
    await context.close();
  }
  {
    const { context, page } = await open('/fixes');
    await page.locator('tbody tr').last().waitFor();
    await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const settings = await api.fixSettings();
      await api.saveFixSettings({ ...settings.fixes, execution: true });
    });
    await page.locator('a[href="/fixes/fix-confirm"]').click();
    const confirm = page.getByRole('button', { name: 'Confirm preview', exact: true });
    await page.waitForFunction(() =>
      [...document.querySelectorAll('button')].some(
        (b) => b.textContent === 'Confirm preview' && !b.disabled,
      ),
    );
    await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const detail = await api.fix('fix-confirm');
      api.fix = async () => ({
        ...detail,
        fix: { ...detail.fix, id: 'other-confirm', repo: 'other/repo' },
      });
      api.fixSettings = async () => {
        throw new Error('Settings unavailable');
      };
    });
    await page.getByRole('link', { name: 'All fixes', exact: false }).evaluate((link) => {
      link.href = '/fixes/other-confirm';
    });
    await page.getByRole('link', { name: 'All fixes', exact: false }).click();
    await page.getByText('Settings unavailable', { exact: true }).waitFor();
    assert.equal(
      await confirm.isEnabled(),
      false,
      'Execution permission is not inherited from the previous repository',
    );
    await context.close();
  }
  {
    const { context, page } = await open('/reviews/review-105');
    await page.getByRole('region', { name: 'Review fix requests' }).waitFor();
    await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const { live } = await window.importDashboard('/src/lib/events.svelte.ts');
      const original = api.fixes;
      window.reviewFixLoads = 0;
      api.fixes = (...args) => {
        window.reviewFixLoads++;
        return original(...args);
      };
      live.fix = { id: 'unrelated', review_job: 'another-review' };
    });
    await settle(page);
    assert.equal(await page.evaluate(() => window.reviewFixLoads), 0);
    await page.evaluate(async () => {
      const { live } = await window.importDashboard('/src/lib/events.svelte.ts');
      live.fix = { id: 'related', review_job: 'review-105' };
    });
    await page.waitForFunction(() => window.reviewFixLoads === 1);
    await context.close();
  }
  {
    const { context, page } = await open('/repositories');
    await page.getByRole('region', { name: 'Connected accounts' }).waitFor();
    const result = await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const { live } = await window.importDashboard('/src/lib/events.svelte.ts');
      const original = api.installations;
      window.accountLoads = 0;
      api.installations = () => {
        window.accountLoads++;
        return original();
      };
      for (const login of ['paused-org', 'offline-org']) await api.owner(login, true);
      live.repos += 1;
      return original();
    });
    await settle(page);
    assert.equal(await page.evaluate(() => window.accountLoads), 0);
    assert.equal(
      result.installations.find((a) => a.account.login === 'paused-org').status,
      'suspended',
    );
    assert.equal(
      result.installations.find((a) => a.account.login === 'offline-org').status,
      'not_installed',
    );
    await context.close();
  }
  {
    // A live refresh during Load more must not discard the requested page.
    const { context, page } = await open('/reviews');
    await page.locator('tbody tr').last().waitFor();
    await page.waitForFunction(async () => {
      const { live } = await window.importDashboard('/src/lib/events.svelte.ts');
      return live.connected;
    });
    await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const { live } = await window.importDashboard('/src/lib/events.svelte.ts');
      const [template] = (await api.jobs()).jobs;
      const history = Array.from({ length: 60 }, (_, i) => ({
        ...template,
        id: `history-${String(i).padStart(2, '0')}`,
        title: `History ${i}`,
      }));
      window.appendGate = [];
      window.jobLoads = 0;
      api.jobs = async (filters = {}) => {
        window.jobLoads++;
        if (filters.before) await new Promise((resolve) => window.appendGate.push(resolve));
        const start = filters.before ? history.findIndex((j) => j.id === filters.before) + 1 : 0;
        const limit = Number(filters.limit || 25);
        return {
          jobs: history.slice(start, start + limit),
          next: history.length > start + limit ? history[start + limit - 1].id : undefined,
        };
      };
      live.job = { ...template, updated: 'first' };
    });
    await page.locator('.result-count').getByText('25 jobs', { exact: true }).waitFor();
    await page.getByRole('button', { name: 'Load more', exact: true }).click();
    await page.waitForFunction(() => window.appendGate.length === 1);
    const loadsBefore = await page.evaluate(async () => {
      const { live } = await window.importDashboard('/src/lib/events.svelte.ts');
      live.job = { ...live.job, updated: 'second' };
      const loads = window.jobLoads;
      // After Svelte schedules its 250 ms refresh timer, a later timer with the same
      // delay is due no earlier, so it runs after the refresh timer has fired.
      await new Promise((resolve) => requestAnimationFrame(resolve));
      await new Promise((resolve) => setTimeout(resolve, 250));
      return loads;
    });
    assert.equal(
      await page.evaluate(() => window.jobLoads),
      loadsBefore,
      'The live refresh waits for the pending page',
    );
    await page.evaluate(() => window.appendGate[0]());
    await page.locator('.result-count').getByText('50 jobs', { exact: true }).waitFor();
    await page.waitForFunction((n) => window.jobLoads === n + 1, loadsBefore);
    await settle(page);
    assert.equal(await page.locator('.result-count').innerText(), '50 jobs');
    await context.close();
  }
  {
    const { context, page } = await open(
      '/reviews?status=complete&kind=index&q=missing&repo=northstar/api',
    );
    await page.getByRole('button', { name: 'Review PR URL', exact: true }).click();
    await page
      .getByLabel('GitHub PR URL', { exact: true })
      .fill('https://github.com/community/project/pull/7');
    await page.getByRole('button', { name: 'Queue private review', exact: true }).click();
    await page.getByText('External · private', { exact: true }).waitFor();
    for (const key of ['status', 'kind', 'q', 'repo'])
      assert.equal(new URL(page.url()).searchParams.has(key), false);
    await context.close();
  }
  {
    const { context, page } = await open('/settings?tab=fixes');
    await page.getByRole('switch', { name: 'Enable fix execution', exact: true }).waitFor();
    const checks = await page.evaluate(async () => {
      const { ConfigDocument } = await window.importDashboard('/src/lib/config.svelte.ts');
      const { validFixLimits, fixLimitRanges } =
        await window.importDashboard('/src/lib/fix-policy.ts');
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const invalid = new ConfigDocument('models: [');
      const invalidYaml = invalid.yaml;
      invalid.overrideRoute('fixer');
      const configured = new ConfigDocument(
        'models: {investigator: {model: inherited}, fixer: {model: selected}}',
      );
      configured.overrideRoute('fixer');
      const policy = (await api.fixSettings()).fixes;
      const ranges = Object.entries(fixLimitRanges).every(([key, [min, max]]) => {
        return (
          [min, max].every((v) =>
            validFixLimits({ ...policy, limits: { ...policy.limits, [key]: v } }),
          ) &&
          [min - 1, max + 1, min + 0.5].every(
            (v) => !validFixLimits({ ...policy, limits: { ...policy.limits, [key]: v } }),
          )
        );
      });
      return {
        invalidUnchanged: invalid.yaml === invalidYaml,
        route: configured.get(['models', 'fixer', 'model'], ''),
        ranges,
      };
    });
    assert.deepEqual(checks, { invalidUnchanged: true, route: 'selected', ranges: true });
    await page.getByText('Delivery and requester permissions', { exact: true }).click();
    await page
      .getByRole('switch', { name: 'Require approval before GitHub writes', exact: true })
      .click();
    await page.getByRole('switch', { name: 'Allow commits to the PR branch', exact: true }).click();
    await choose(page, 'Preferred delivery', 'Commit to PR branch');
    await choose(page, 'Preferred delivery', 'Patch preview');
    assert.equal(
      await page
        .getByRole('switch', { name: 'Require approval before GitHub writes', exact: true })
        .getAttribute('aria-checked'),
      'false',
    );
    await page.getByText('Sandbox, tests and resource limits', { exact: true }).click();
    await edit(page, 'fix-limit-model_requests', '1');
    assert.equal(
      await page.getByRole('button', { name: 'Save changes', exact: true }).isEnabled(),
      false,
    );
    await edit(page, 'fix-limit-model_requests', '50');
    await edit(page, 'fix-test-timeout', '3601');
    assert.equal(
      await page.getByRole('button', { name: 'Save changes', exact: true }).isEnabled(),
      false,
    );
    await edit(page, 'fix-test-timeout', '300');
    await page.getByRole('button', { name: 'Save changes', exact: true }).click();
    await page.getByText('Settings saved.', { exact: true }).waitFor();
    // Render a saved command containing escapes, then edit it without changing argv.
    const argv = ['printf', 'a\tb', 'line\nnext', 'quote"slash\\'];
    await page.evaluate(async (argv) => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const data = await api.fixSettings();
      await api.saveFixSettings({ ...data.fixes, test_command: argv });
    }, argv);
    await page.getByRole('link', { name: 'Fixes', exact: true }).click();
    await page.getByRole('link', { name: 'Fix settings', exact: true }).click();
    await page.getByText('Sandbox, tests and resource limits', { exact: true }).click();
    await page
      .getByLabel('Test command (argv)', { exact: true })
      .evaluate((input) => input.dispatchEvent(new Event('input', { bubbles: true })));
    assert.deepEqual(
      await page.locator('.argv code').allTextContents(),
      argv.map((a, i) => `${i}: ${JSON.stringify(a)}`),
    );
    // Save a changed review route, but make only the fix-policy save fail.
    await edit(page, 'fix-limit-max_files', '9');
    await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      api.saveFixSettings = async () => {
        throw new Error('Fix policy unavailable');
      };
    });
    await page.getByText('Fix model routes', { exact: true }).click();
    await page.getByRole('switch', { name: 'Override fixer model', exact: true }).click();
    await edit(page, 'model-fixer-name', 'partial-save-model');
    await page.getByRole('button', { name: 'Save changes', exact: true }).click();
    await page
      .getByText(
        'Fix policy unavailable Review configuration was saved; fix policy changes are still unsaved.',
        { exact: true },
      )
      .waitFor();
    await context.close();
  }
  {
    // Key isolation follows Rust's provider defaults and ignores same-origin edits.
    const { context, page } = await open('/settings?tab=fixes');
    await page.getByRole('switch', { name: 'Enable fix execution', exact: true }).waitFor();
    const isolation = await page.evaluate(async () => {
      const { ConfigDocument } = await window.importDashboard('/src/lib/config.svelte.ts');
      const native = () =>
        new ConfigDocument(
          'models:\n  investigator: {protocol: anthropic, api_key_env: SHARED, model: m}\n',
        );
      const move = (doc, role, url) => {
        const before = doc.routeOrigin(['models', role]);
        doc.set(['models', role, 'base_url'], url);
        doc.isolateRouteKey(['models', role], before);
        return doc.get(['models', role, 'api_key_env'], '');
      };
      const out = {};
      out.nativeInvestigator = move(native(), 'validator', 'https://other.example/v1');
      out.sameNativeHost = move(native(), 'validator', 'https://api.anthropic.com');
      const fixer = native();
      fixer.overrideRoute('fixer');
      out.fixer = move(fixer, 'fixer', 'https://fixer.example/v1');
      const verifier = native();
      verifier.overrideRoute('fix_verifier');
      out.fixVerifier = move(verifier, 'fix_verifier', 'https://verifier.example/v1');
      const deliberate = native();
      deliberate.set(['models', 'validator', 'base_url'], 'https://other.example/v1');
      out.sameOriginEdit = move(deliberate, 'validator', 'https://other.example/v2');
      const gemini = native();
      gemini.set(['models', 'validator', 'model'], 'v');
      const before = gemini.routeOrigin(['models', 'validator']);
      gemini.set(['models', 'validator', 'protocol'], 'gemini');
      gemini.isolateRouteKey(['models', 'validator'], before);
      out.protocolHost = gemini.get(['models', 'validator', 'api_key_env'], '');
      const worker = new ConfigDocument(
        'models:\n  investigator: {protocol: openai, api_key_env: MAIN, fallback: {}}\n  workers: [{protocol: anthropic, api_key_env: SHARED}]\nmodel_presets:\n  strong:\n    investigator: {protocol: anthropic, api_key_env: SHARED}\n',
      );
      worker.selectPreset('strong');
      out.worker = move(worker, 'investigator', 'https://other.example/v1');
      out.emptyIsNotNative = new ConfigDocument(
        'models:\n  investigator: {protocol: anthropic, base_url: "", api_key_env: K, model: m}\n',
      ).routeOrigin(['models', 'investigator']);
      return out;
    });
    assert.deepEqual(isolation, {
      nativeInvestigator: 'REVERA_VALIDATOR_API_KEY',
      sameNativeHost: 'SHARED',
      fixer: 'REVERA_FIXER_API_KEY',
      fixVerifier: 'REVERA_FIX_VERIFIER_API_KEY',
      sameOriginEdit: 'SHARED',
      protocolHost: 'REVERA_VALIDATOR_API_KEY',
      worker: 'REVERA_STRONG_INVESTIGATOR_API_KEY',
      emptyIsNotNative: '',
    });
    // Toggling a skill keeps a comment above `enabled:` and long descriptions unfolded.
    const toggled = await page.evaluate(async () => {
      const { setSkillEnabled } = await window.importDashboard('/src/lib/playbook.ts');
      const long = 'word '.repeat(40).trim();
      return [
        setSkillEnabled(
          `---\nname: n\n# why\nenabled: false\ndescription: ${long}\n---\nb\n`,
          true,
        ),
        setSkillEnabled(`---\nname: n\ndescription: d\n# last\nenabled: false\n---\nb\n`, true),
      ].concat([long]);
    });
    assert.equal(toggled[0], `---\nname: n\n# why\ndescription: ${toggled[2]}\n---\nb\n`);
    assert.equal(toggled[1], '---\nname: n\ndescription: d\n# last\n---\nb\n');
    // The fixer form commits isolation on change, and only when the origin moves.
    await page.getByText('Fix model routes', { exact: true }).click();
    await page.getByRole('switch', { name: 'Override fixer model', exact: true }).click();
    const env = page.locator('#model-fixer-env');
    const shared = await env.inputValue();
    await edit(page, 'model-fixer-endpoint', 'https://fixer.example.com/v1');
    assert.equal(await env.inputValue(), 'REVERA_FIXER_API_KEY');
    await edit(page, 'model-fixer-env', shared);
    await edit(page, 'model-fixer-endpoint', 'https://fixer.example.com/v2');
    assert.equal(await env.inputValue(), shared, 'A same-origin edit keeps the chosen key');
    // A cleared number shows the stored value again instead of a blank field.
    await page.locator('#model-fixer-tokens').fill('');
    await page.locator('#model-fixer-tokens').press('Tab');
    assert.equal(await page.locator('#model-fixer-tokens').inputValue(), '16000');
    await context.close();
  }
  {
    // A permanently closed EventSource (HTTP error) is reopened; transient drops are not.
    const { context, page } = await open('/');
    const result = await page.evaluate(async () => {
      const { connectEventSource, live } = await window.importDashboard(
        '/src/lib/events.svelte.ts',
      );
      class Fake extends EventTarget {
        readyState = EventSource.CONNECTING;
        close() {
          this.readyState = EventSource.CLOSED;
        }
      }
      const made = [];
      const stop = connectEventSource(
        () => {
          const source = new Fake();
          made.push(source);
          return source;
        },
        5,
        20,
      );
      const until = async (check) => {
        for (let i = 0; i < 200 && !check(); i++) await new Promise((r) => setTimeout(r, 10));
        return check();
      };
      made[0].readyState = EventSource.OPEN;
      made[0].onopen();
      made[0].readyState = EventSource.CLOSED;
      made[0].onerror();
      const reopened = await until(() => made.length === 2);
      const resync = live.resync;
      made[1].readyState = EventSource.OPEN;
      made[1].onopen();
      const resynced = live.resync === resync + 1 && live.connected;
      made[1].readyState = EventSource.CONNECTING;
      made[1].onerror();
      await new Promise((r) => setTimeout(r, 200));
      const transient = made.length;
      made[1].readyState = EventSource.CLOSED;
      made[1].onerror();
      stop();
      await new Promise((r) => setTimeout(r, 200));
      return { reopened, resynced, transient, afterStop: made.length };
    });
    assert.deepEqual(result, { reopened: true, resynced: true, transient: 2, afterStop: 2 });
    await context.close();
  }
  {
    // A failed review submission offers no list reload that would look like a retry.
    const { context, page } = await open('/repositories');
    await choose(page, 'Trigger for northstar/api', 'Auto');
    await page.getByText('northstar/api: trigger saved.', { exact: true }).waitFor();
    await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      api.review = async () => {
        throw new Error('Review queue unavailable');
      };
    });
    await page.getByRole('button', { name: 'Actions for northstar/api', exact: true }).click();
    await page.getByRole('menuitem', { name: 'Review a pull request' }).click();
    await page.getByRole('button', { name: /251 Handle connection timeouts/ }).click();
    const dialog = page.getByRole('dialog');
    await dialog.getByText('Review queue unavailable', { exact: true }).waitFor();
    assert.equal(await dialog.getByRole('button', { name: 'Try again', exact: true }).count(), 0);
    await context.close();
  }
  {
    // Collapsed files of a large patch render no diff body until opened.
    const { context, page } = await open('/fixes/fix-ready');
    await page.getByRole('region', { name: 'Patch diff', exact: true }).waitFor();
    await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const { live } = await window.importDashboard('/src/lib/events.svelte.ts');
      const original = api.fix;
      api.fix = async (...args) => {
        const result = await original(...args);
        result.patch = Array.from(
          { length: 7 },
          (_, i) => `diff --git a/f${i} b/f${i}\n--- a/f${i}\n+++ b/f${i}\n@@ -1 +1 @@\n-a\n+b\n`,
        ).join('');
        return result;
      };
      live.fix = { ...(await original('fix-ready')).fix };
    });
    await page.getByText('f6', { exact: true }).waitFor();
    assert.equal(await page.locator('.diff-file').count(), 7);
    assert.equal(await page.locator('.diff-file pre').count(), 1);
    await page.locator('.diff-file summary').nth(3).click();
    await page.locator('pre[aria-label="Diff for f3"]').waitFor();
    assert.equal(await page.locator('.diff-file pre').count(), 2);
    await context.close();
  }
  {
    // Confirmation copy follows the server's automatic-draft decision, not live capabilities.
    const { context, page } = await open('/fixes/fix-confirm');
    await page.getByRole('button', { name: 'Confirm preview', exact: true }).waitFor();
    await page.getByText('This starts sandboxed model work, not a GitHub write.').waitFor();
    await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const { live } = await window.importDashboard('/src/lib/events.svelte.ts');
      const original = api.fix;
      // Settings still require approval: only the server's field can raise the warning.
      api.fix = async (...args) => {
        const result = await original(...args);
        result.auto_publish_draft_pr = true;
        result.delivery = result.delivery.map((cap) => ({
          ...cap,
          available: cap.mode === 'patch',
          reason: cap.mode === 'patch' ? '' : 'PR metadata unavailable',
        }));
        return result;
      };
      live.fix = { ...(await original('fix-confirm')).fix };
      window.originalFix = original;
    });
    await page
      .getByText(
        'Automatic draft pull request delivery is enabled for this repository: a ready preview may publish as a draft PR without further approval.',
      )
      .waitFor();
    const external = await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const { mockFixRequest } = await window.importDashboard('/src/lib/mock-fixes.ts');
      const original = window.originalFix;
      const settings = await api.fixSettings();
      await api.saveFixSettings({
        ...settings.fixes,
        require_approval: false,
        delivery: 'draft_pr',
        external: true,
      });
      window.mockDetailAuto = (await original('fix-confirm')).auto_publish_draft_pr;
      const job = {
        id: 'external-plan',
        source: 'external',
        status: 'complete',
        kind: 'review',
        repo: 'community/search',
      };
      return mockFixRequest(
        new URL('https://revera.example.com/api/fixes/plan?job=external-plan'),
        'GET',
        undefined,
        {
          jobs: [job],
          findings: () => [{ id: 'abc123456789' }],
          stale: new Map(),
          yaml: '',
          emit: () => {},
        },
      ).auto_publish_draft_pr;
    });
    assert.equal(external, false, 'External previews never auto-publish');
    assert.equal(await page.evaluate(() => window.mockDetailAuto), true);
    // An older server without the field, with settings unavailable, makes no promise.
    await page.evaluate(async () => {
      const { api } = await window.importDashboard('/src/lib/api.ts');
      const { live } = await window.importDashboard('/src/lib/events.svelte.ts');
      const original = api.fix;
      api.fix = async (...args) => {
        const result = await original(...args);
        delete result.auto_publish_draft_pr;
        return result;
      };
      api.fixSettings = async () => {
        throw new Error('Settings unavailable');
      };
      live.fix = { ...live.fix, updated_at: 'again' };
    });
    await page.getByText('Settings unavailable', { exact: true }).waitFor();
    await page
      .getByText('Depending on fix settings, a ready preview may publish', { exact: false })
      .waitFor();
    assert.equal(
      await page.getByText('This starts sandboxed model work, not a GitHub write.').count(),
      0,
    );
    await context.close();
  }
}
