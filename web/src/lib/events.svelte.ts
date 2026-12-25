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
  return connectEventSource();
}

// The browser retries transient drops itself, but stops for good after an HTTP error
// (for example 401 or a proxy 5xx). Reopen a closed source with capped backoff.
export function connectEventSource(
  create: () => EventSource = () => new EventSource('/api/events'),
  baseDelay = 1000,
  maxDelay = 30000,
) {
  let source: EventSource;
  let disconnected = false;
  let stopped = false;
  let delay = baseDelay;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const open = () => {
    timer = undefined;
    source = create();
    source.onopen = () => {
      live.connected = true;
      delay = baseDelay;
      if (disconnected) {
        live.resync += 1;
        live.repos += 1;
      }
      disconnected = false;
    };
    source.onerror = () => {
      live.connected = false;
      disconnected = true;
      if (stopped || timer || source.readyState !== EventSource.CLOSED) return;
      timer = setTimeout(open, delay);
      delay = Math.min(delay * 2, maxDelay);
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
  };
  open();
  return () => {
    stopped = true;
    clearTimeout(timer);
    source.close();
    live.connected = false;
  };
}
