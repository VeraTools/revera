import { api } from './api';
import type { ModelPresets } from './types';

// The server's name for the plain `models` block.
export const primary = 'primary';
export const modelPresets = $state<ModelPresets>({ presets: [], default: primary, repos: {} });

export const presetLabel = (name: string) => (name === primary ? 'Primary' : name);

let generation = 0;
// Menus only offer presets, so a failed load just hides them.
export async function loadModelPresets() {
  const current = ++generation;
  const next = await api.modelPresets().catch(() => ({ presets: [], default: primary, repos: {} }));
  if (current === generation) Object.assign(modelPresets, next);
}
