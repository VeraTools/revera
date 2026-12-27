<script lang="ts">
  import { modelPresets, presetLabel } from '#lib/presets.svelte';
  import SelectField from './SelectField.svelte';

  let { id, repo, value = $bindable('') }: { id: string; repo?: string; value?: string } = $props();
  const inherited = $derived((repo && modelPresets.repos[repo]) || modelPresets.default);
  const options = $derived([
    { value: '', label: `Default (${presetLabel(inherited)})` },
    ...modelPresets.presets.map((name) => ({ value: name, label: presetLabel(name) })),
  ]);
</script>

{#if modelPresets.presets.length}
  <div class="field">
    <label for={id}>Model preset</label>
    <SelectField {id} {value} {options} onchange={(next) => (value = next)} />
    <small>Which models run this review.</small>
  </div>
{/if}
