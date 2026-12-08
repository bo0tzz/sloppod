import type { SecretRequest } from './api.ts';

/**
 * The browser halves of sealers (ADR 36), registered by the sealer's name: each seals the values typed into the secret
 * form, checks its own result as the runtime will, and gives back only the sealed file. Nothing typed into the form
 * goes anywhere else. A sealer that brings browser code ships it here.
 */
export type BrowserSealer = {
  /** Whether the template's placeholders sit where the sealer encrypts, and their names; throws why not. */
  check(request: SecretRequest): string[];
  /** The sealed file, checked; throws why it couldn't. */
  seal(request: SecretRequest, values: Record<string, string>): string;
};

const sealers: Record<string, () => Promise<BrowserSealer>> = { sops: loadSops };

/** The sealer for a request's `sealer`, loaded on first use; none for one this UI doesn't have. */
export function browserSealer(name: string): Promise<BrowserSealer> | undefined {
  return Object.hasOwn(sealers, name) ? sealers[name]() : undefined;
}

type GoRuntime = { importObject: WebAssembly.Imports; run(instance: WebAssembly.Instance): Promise<void> };
type SopsModule = { check(input: string): string; seal(input: string): string; verify(input: string): string };
declare global {
  // Go's glue (`wasm_exec.js`) and what the sops module sets once it runs (`ui/sealers/sops/main.go`).
  var Go: (new () => GoRuntime) | undefined;
  var sloppodSops: SopsModule | undefined;
}

function loadScript(src: string): Promise<void> {
  return new Promise((resolve, reject) => {
    const script = document.createElement('script');
    script.src = src;
    script.onload = () => resolve();
    script.onerror = () => reject(new Error(`couldn't load ${src}`));
    document.head.append(script);
  });
}

/** What the module answered: `{ok}` or `{error}`. */
function answer<T>(text: string): T {
  const out = JSON.parse(text) as { ok?: T; error?: string };
  if (out.error !== undefined) throw new Error(out.error);
  return out.ok as T;
}

let sops: Promise<BrowserSealer> | undefined;

/** sops itself, compiled to WebAssembly (`ui/sealers/sops`): several megabytes, so only fetched once a form opens. */
function loadSops(): Promise<BrowserSealer> {
  sops ??= (async () => {
    if (!globalThis.Go) await loadScript('/sealers/wasm_exec.js');
    const go = new globalThis.Go!();
    const response = fetch('/sealers/sops.wasm');
    const { instance } = await WebAssembly.instantiateStreaming(response, go.importObject);
    // It registers `sloppodSops` and then waits, serving calls, for as long as the page lives.
    void go.run(instance);
    const module = globalThis.sloppodSops;
    if (!module) throw new Error('the sops sealer didn’t start');
    const input = (request: SecretRequest) => ({ format: request.format, template: request.template, rule: request.keys.settings });
    return {
      check: (request) => answer<string[]>(module.check(JSON.stringify(input(request)))),
      seal: (request, values) =>
        answer<string>(
          module.seal(
            JSON.stringify({
              ...input(request),
              fields: Object.fromEntries(request.fields.map((field) => [field.name, { encoding: field.encoding }])),
              values,
            }),
          ),
        ),
    };
  })();
  // A failed load can be tried again.
  sops.catch(() => (sops = undefined));
  return sops;
}
