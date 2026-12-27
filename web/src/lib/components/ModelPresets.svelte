<script lang="ts">
  import type { ConfigDocument } from '#lib/config.svelte';
  import { presetLabel, primary } from '#lib/presets.svelte';
  import SelectField from './SelectField.svelte';

  let {
    config,
    selected,
    onselect,
    onselectdefault,
  }: {
    config: ConfigDocument;
    selected: string | null | undefined;
    onselect: (name: string) => void;
    onselectdefault: (name: string | null) => void;
  } = $props();
  // Words that already mean something in a PR comment; the server refuses them too.
  const reserved = [
    primary,
    'review',
    'quick',
    'standard',
    'deep',
    'fix',
    'help',
    'all',
    'status',
    'cancel',
  ];
  const names = $derived(config.presets());
  const options = $derived(
    [primary, ...names].map((name) => ({ value: name, label: presetLabel(name) })),
  );
  let adding = $state(false);
  let name = $state('');
  const problem = $derived(
    !name
      ? ''
      : !/^[a-z0-9]([a-z0-9-]{0,30}[a-z0-9])?$/.test(name)
        ? 'Use up to 32 lowercase letters, digits and hyphens.'
        : reserved.includes(name)
          ? 'This name is already a Revera command.'
          : names.includes(name)
            ? 'This preset already exists.'
            : '',
  );
  function add(event: SubmitEvent) {
    event.preventDefault();
    if (!name || problem) return;
    config.addPreset(name);
    onselect(name);
    name = '';
    adding = false;
  }
  function remove() {
    const removed = config.preset;
    if (!window.confirm(`Remove the model preset ${removed}?`)) return;
    config.removePreset(removed);
    if (selected === removed) onselectdefault(null);
    onselect('');
  }
</script>

<section class="model-presets" aria-label="Model presets">
  <div class="section-heading">
    <div>
      <h2>Model presets</h2>
      <p>
        {names.length
          ? 'Reviews use the default unless a comment, rerun or review request picks another preset.'
          : 'Save a second set of models, such as a stronger one for important pull requests.'}
      </p>
    </div>
    {#if !adding}<button class="button small" onclick={() => (adding = true)}>
        Add preset
      </button>{/if}
  </div>
  {#if adding}
    <form onsubmit={add}>
      <div class="field">
        <label for="preset-name">Preset name</label>
        <input
          id="preset-name"
          bind:value={name}
          placeholder="strong"
          autocomplete="off"
          spellcheck="false"
        />
        <small>
          {problem || 'Starts as a copy of the models below. People type this name in PR comments.'}
        </small>
      </div>
      <div class="actions">
        <button
          type="button"
          class="button small"
          onclick={() => {
            adding = false;
            name = '';
          }}
        >
          Cancel
        </button>
        <button type="submit" class="button primary small" disabled={!name || !!problem}>
          Create preset
        </button>
      </div>
    </form>
  {/if}
  {#if names.length}
    <div class="field-grid">
      <div class="field">
        <label for="default-preset">Default for reviews</label>
        <SelectField
          id="default-preset"
          value={selected && names.includes(selected) ? selected : primary}
          {options}
          onchange={(value) => onselectdefault(value === primary ? null : value)}
        />
        <small>Repositories with their own revera.yaml keep their own models.</small>
      </div>
      <div class="field">
        <label for="edit-preset">Edit models of</label>
        <SelectField
          id="edit-preset"
          value={config.preset || primary}
          {options}
          onchange={(value) => onselect(value === primary ? '' : value)}
        />
        {#if config.preset}<small>
            <button type="button" class="text-link" onclick={remove}>Remove this preset</button>
          </small>{/if}
      </div>
    </div>
  {/if}
</section>

<style>
  .model-presets {
    margin: 24px 0;
  }
  .actions {
    margin-top: 12px;
  }
</style>
