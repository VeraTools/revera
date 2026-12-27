<script lang="ts">
  import { modelPresets, presetLabel } from '#lib/presets.svelte';
  import SelectField from './SelectField.svelte';

  let { id, value = $bindable('') }: { id: string; value?: string } = $props();
  const options = $derived([
    { value: '', label: `Default (${presetLabel(modelPresets.default)})` },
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
