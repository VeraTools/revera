import type { JobSummary, FixSummary } from './types';

export const live = $state<{
  job?: JobSummary;
  fix?: FixSummary;
  repos: number;
  resync: number;
  connected: boolean;
}>({
  job: undefined,
  fix: undefined,
  repos: 0,
  resync: 0,
  connected: false,
});

export function connectEvents() {
  if (import.meta.env.VITE_MOCK === '1') {
    let clean: (() => void) | undefined;
    let closed = false;
    void import('./mock').then(({ subscribeMock }) => {
      if (closed) return;
      live.connected = true;
      clean = subscribeMock((event, payload) => {
        if (event === 'job') live.job = payload as JobSummary;
        else if (event === 'fix') live.fix = payload as FixSummary;
        else if (event === 'repos') live.repos += 1;
        else if (event === 'resync') {
          live.resync += 1;
          live.repos += 1;
        }
      });
    });
    return () => {
      closed = true;
      clean?.();
      live.connected = false;
    };
  }
  const source = new EventSource('/api/events');
  let disconnected = false;
  source.onopen = () => {
    live.connected = true;
    if (disconnected) {
      live.resync += 1;
      live.repos += 1;
    }
    disconnected = false;
  };
  source.onerror = () => {
    live.connected = false;
    disconnected = true;
  };
  source.addEventListener('job', (event) => {
    try {
      live.job = JSON.parse((event as MessageEvent).data) as JobSummary;
    } catch {
      /* Ignore malformed events; the next fetch remains authoritative. */
    }
  });
  source.addEventListener('repos', () => {
    live.repos += 1;
  });
  source.addEventListener('fix', (event) => {
    try {
      live.fix = JSON.parse((event as MessageEvent).data) as FixSummary;
    } catch {
      /* The next fetch remains authoritative. */
    }
  });
  source.addEventListener('resync', () => {
    live.resync += 1;
    live.repos += 1;
  });
  return () => {
    source.close();
    live.connected = false;
  };
}
