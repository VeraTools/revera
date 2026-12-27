import { api } from './api';
import type { ModelPresets } from './types';

// The server's name for the plain `models` block.
export const primary = 'primary';
export const modelPresets = $state<ModelPresets>({ presets: [], default: primary });

export const presetLabel = (name: string) => (name === primary ? 'Primary' : name);

// Menus only offer presets, so a failed load just hides them.
export async function loadModelPresets() {
  try {
    Object.assign(modelPresets, await api.modelPresets());
  } catch {
    /* Retried on the next load. */
  }
}
