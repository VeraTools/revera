import { parseDocument, isMap, isScalar, isSeq } from 'yaml';
import type { Pair } from 'yaml';

export type ConfigPath = (string | number)[];
const nativeOrigins: Record<string, string> = {
  anthropic: 'https://api.anthropic.com',
  gemini: 'https://generativelanguage.googleapis.com',
};
export const triggers = [
  { value: 'mention', label: 'Mention' },
  { value: 'auto', label: 'Auto' },
  { value: 'off', label: 'Off' },
];
export const modes = [
  { value: 'quick', label: 'Quick' },
  { value: 'standard', label: 'Standard' },
  { value: 'deep', label: 'Deep' },
];

export const protocols = [
  { value: 'openai-chat', label: 'Chat completions' },
  { value: 'openai-responses', label: 'Responses' },
  { value: 'anthropic', label: 'Messages' },
  { value: 'gemini', label: 'Generate content' },
  { value: 'scripted', label: 'Scripted (local transcript)' },
];
export const efforts = ['none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'];
export const backends = [
  { value: 'blink-code', label: 'Blink Code (on-device, int8)' },
  { value: 'local', label: 'Potion Code (on-device)' },
  { value: 'api', label: 'API endpoint' },
];
// The server rejects these vera.embedding fields unless vera.backend is api.
const apiEmbeddingTuning = ['max_concurrent_requests', 'max_in_flight_inputs', 'timeout_secs'];

export class ConfigDocument {
  private document = parseDocument('');
  private revision = $state(0);
  // API-only embedding tuning set aside while an on-device backend is selected,
  // so switching back to the API before reloading keeps it.
  private stashedTuning: Pair[] = [];
  // The validator route set aside while the validator inherits the investigator.
  private stashedValidator?: Pair;
  yaml = $state('');
  errors = $state<string[]>([]);
  constructor(yaml: string) {
    this.replace(yaml);
  }
  replace(yaml: string) {
    this.document = parseDocument(yaml);
    this.stashedTuning = [];
    this.stashedValidator = undefined;
    this.yaml = yaml;
    this.errors = this.document.errors.map((error) => error.message);
    this.revision++;
  }
  get(path: ConfigPath, fallback: string): string;
  get(path: ConfigPath, fallback: number): number;
  get(path: ConfigPath, fallback: boolean): boolean;
  get<T>(path: ConfigPath, fallback: T): T;
  get<T>(path: ConfigPath, fallback: T): T {
    this.revision;
    let value = this.document.getIn(path);
    if (
      value === undefined &&
      path[0] === 'models' &&
      ['validator', 'fixer', 'fix_verifier'].includes(String(path[1])) &&
      !this.document.hasIn(['models', path[1]])
    )
      value = this.get(['models', this.inheritedRole(String(path[1])), ...path.slice(2)], fallback);
    if (value && typeof value === 'object' && 'toJSON' in value)
      value = (value as { toJSON: () => unknown }).toJSON();
    return value === undefined || value === null ? fallback : (value as T);
  }
  has(path: ConfigPath) {
    this.revision;
    return this.document.hasIn(path);
  }
  private inheritedRole(role: string) {
    return role === 'fix_verifier' ? 'validator' : 'investigator';
  }
  overrideRoute(role: 'fixer' | 'fix_verifier') {
    if (this.errors.length || this.has(['models', role])) return;
    let inherited = this.inheritedRole(role);
    if (inherited === 'validator' && !this.has(['models', inherited])) inherited = 'investigator';
    const route = this.document.getIn(['models', inherited]);
    this.document.setIn(
      ['models', role],
      isMap(route)
        ? route.clone()
        : this.document.createNode({
            protocol: 'openai-chat',
            base_url: '',
            api_key_env: 'REVERA_MODEL_API_KEY',
            model: '',
          }),
    );
    this.yaml = this.document.toString();
    this.revision++;
  }
  set(path: ConfigPath, value: unknown) {
    if (this.errors.length) return;
    if (
      path[0] === 'models' &&
      ['investigator', 'validator'].includes(String(path[1])) &&
      !this.document.hasIn(['models', 'investigator'])
    ) {
      this.document.setIn(
        ['models', 'investigator'],
        this.document.createNode({
          protocol: 'openai-chat',
          base_url: '',
          api_key_env: 'REVERA_MODEL_API_KEY',
          model: '',
        }),
      );
    }
    if (
      path[0] === 'models' &&
      path[1] === 'validator' &&
      !this.document.hasIn(['models', 'validator'])
    ) {
      const investigator = this.document.getIn(['models', 'investigator']);
      this.document.setIn(
        ['models', 'validator'],
        isMap(investigator) ? investigator.clone() : this.document.createNode({}),
      );
    }
    // New collections must be YAML nodes so subsequent nested form edits work.
    // Leave scalar updates as values to preserve their existing comments.
    this.document.setIn(
      path,
      value !== null && typeof value === 'object' ? this.document.createNode(value) : value,
    );
    if (path[0] === 'models' && ['investigator', 'validator'].includes(String(path[1]))) {
      const investigator = this.document.getIn(['models', 'investigator']);
      const validator = this.document.getIn(['models', 'validator']);
      if (
        isMap(investigator) &&
        isMap(validator) &&
        JSON.stringify(investigator.toJSON()) === JSON.stringify(validator.toJSON())
      ) {
        this.document.deleteIn(['models', 'validator']);
      }
    }
    this.yaml = this.document.toString();
    this.revision++;
  }
  // Mirrors the providers: an absent base_url uses the protocol's native host
  // (src/provider/{anthropic,gemini}.rs); a present one, even empty, is used as is.
  routeOrigin(route: ConfigPath) {
    const url = this.get<unknown>([...route, 'base_url'], undefined);
    if (url === undefined) return nativeOrigins[this.get([...route, 'protocol'], '')] || '';
    try {
      return new URL(String(url).trim()).origin;
    } catch {
      return '';
    }
  }
  // A route moved to another origin must not keep sending a key that another route
  // uses for a different host. Edits that keep the origin never change the key.
  isolateRouteKey(role: string, originBefore: string) {
    const path = ['models', role];
    const origin = this.routeOrigin(path);
    if (!origin || origin === originBefore) return false;
    const key = this.get([...path, 'api_key_env'], '');
    const own = `REVERA_${role.toUpperCase()}_API_KEY`;
    if (!key || key === own) return false;
    const shared = ['investigator', 'validator', 'fixer', 'fix_verifier'].some(
      (other) =>
        other !== role &&
        this.get(['models', other, 'api_key_env'], '') === key &&
        this.routeOrigin(['models', other]) !== origin,
    );
    if (shared) this.set([...path, 'api_key_env'], own);
    return shared;
  }
  remove(path: ConfigPath) {
    if (this.errors.length) return;
    this.document.deleteIn(path);
    this.yaml = this.document.toString();
    this.revision++;
  }
  // Turning the separate validator off and on again must not lose its route.
  setSeparateValidator(enabled: boolean) {
    if (this.errors.length) return;
    const path = ['models', 'validator'];
    const models = this.document.getIn(['models']);
    if (!isMap(models)) return;
    if (!enabled) {
      // Keep the whole pair, so comments on the key survive too.
      const pair = models.items.find((p) => isScalar(p.key) && p.key.value === 'validator');
      if (!pair) return;
      this.stashedValidator = pair;
      this.remove(path);
    } else if (this.stashedValidator && !this.has(path)) {
      models.items.push(this.stashedValidator);
      this.stashedValidator = undefined;
      this.yaml = this.document.toString();
      this.revision++;
    }
  }
  private fallbackList(role: string) {
    if (this.errors.length) return;
    const path = ['models', role, 'fallback'];
    if (role === 'validator' && !this.has(['models', role])) {
      const route = this.document.getIn(['models', 'investigator']);
      if (isMap(route)) this.document.setIn(['models', role], route.clone());
    }
    if (!this.has(path)) this.set(path, []);
    const node = this.document.getIn(path);
    return isSeq(node) ? node : undefined;
  }
  addFallback(role: string) {
    const route = this.get<Record<string, unknown>>(['models', role], {
      protocol: 'openai-chat',
      base_url: '',
      api_key_env: 'REVERA_MODEL_API_KEY',
    });
    const { fallback: _fallback, ...fields } = route;
    const routes = this.fallbackList(role);
    if (!routes) return;
    routes.add(this.document.createNode({ ...fields, model: '' }));
    this.yaml = this.document.toString();
    this.revision++;
  }
  changeFallback(role: string, index: number, direction?: -1 | 1) {
    const routes = this.fallbackList(role);
    if (!routes || index < 0 || index >= routes.items.length) return;
    if (direction) {
      const target = index + direction;
      if (target < 0 || target >= routes.items.length) return;
      [routes.items[index], routes.items[target]] = [routes.items[target], routes.items[index]];
    } else {
      routes.items.splice(index, 1);
      if (!routes.items.length) this.document.deleteIn(['models', role, 'fallback']);
    }
    this.yaml = this.document.toString();
    this.revision++;
  }
  setRetrievalEnabled(enabled: boolean) {
    // Preserve the meaning of an existing block with an implicit backend.
    if (enabled && !this.has(['vera'])) this.set(['vera', 'backend'], 'blink-code');
    this.set(['vera', 'enabled'], enabled);
    this.syncEmbeddingTuning();
  }
  setBackend(value: string) {
    this.set(['vera', 'backend'], value);
    this.syncEmbeddingTuning();
  }
  private syncEmbeddingTuning() {
    if (this.errors.length || !this.has(['vera'])) return;
    const name = (pair: Pair) => (isScalar(pair.key) ? String(pair.key.value) : '');
    const embedding = this.document.getIn(['vera', 'embedding']);
    if (this.get(['vera', 'backend'], 'local') === 'api') {
      if (!this.stashedTuning.length) return;
      const target = isMap(embedding) ? embedding : this.document.createNode({});
      for (const pair of this.stashedTuning) if (!target.has(name(pair))) target.items.push(pair);
      if (target !== embedding) this.document.setIn(['vera', 'embedding'], target);
      this.stashedTuning = [];
    } else if (this.get(['vera', 'enabled'], true) && isMap(embedding)) {
      // A disabled section is not validated, so tuning only moves when it would be rejected.
      const tuning = embedding.items.filter((pair) => apiEmbeddingTuning.includes(name(pair)));
      if (!tuning.length) return;
      this.stashedTuning = [
        ...this.stashedTuning.filter((old) => !tuning.some((pair) => name(pair) === name(old))),
        ...tuning,
      ];
      embedding.items = embedding.items.filter((pair) => !tuning.includes(pair));
      if (!embedding.items.length) this.document.deleteIn(['vera', 'embedding']);
    } else return;
    this.yaml = this.document.toString();
    this.revision++;
  }

  setRerankerEnabled(enabled: boolean, useEmbedding = false) {
    if (!enabled) {
      this.remove(['vera', 'reranker']);
      return;
    }
    this.set(['vera', 'reranker'], {
      base_url: useEmbedding
        ? this.get(['vera', 'embedding', 'base_url'], '')
        : 'https://api.example.com/v1',
      model: useEmbedding ? '' : 'model-name',
      api_key_env: useEmbedding
        ? this.get(['vera', 'embedding', 'api_key_env'], 'EMBEDDING_API_KEY')
        : 'RERANKER_API_KEY',
    });
  }
  setRerankerFormat(value: string) {
    if (value) this.set(['vera', 'reranker', 'protocol'], value);
    else this.remove(['vera', 'reranker', 'protocol']);
  }
  effort(path: ConfigPath) {
    const value = this.get<unknown>([...path, 'reasoning'], 'medium');
    return value && typeof value === 'object'
      ? String((value as Record<string, unknown>).effort ?? 'medium')
      : String(value);
  }
  setEffort(path: ConfigPath, value: string) {
    const reasoning = this.get<unknown>([...path, 'reasoning'], 'medium');
    this.set(
      reasoning && typeof reasoning === 'object'
        ? [...path, 'reasoning', 'effort']
        : [...path, 'reasoning'],
      value,
    );
  }
  referencedEnv() {
    this.revision;
    const names = new Set<string>();
    const walk = (value: unknown, key = '') => {
      if (typeof value === 'string') {
        if (key === 'api_key_env' && value) names.add(value);
        for (const match of value.matchAll(/\$\{([A-Za-z_][A-Za-z0-9_]*)\}/g)) names.add(match[1]);
      } else if (Array.isArray(value)) value.forEach((item) => walk(item));
      else if (value && typeof value === 'object')
        Object.entries(value).forEach(([name, item]) => walk(item, name));
    };
    try {
      walk(this.document.toJS());
    } catch {
      /* Invalid YAML is reported by the editor. */
    }
    return [...names].sort();
  }
}
