import { parseObj, parseStl, transferables, type ModelFormat } from './model-parse.ts';

self.onmessage = (event: MessageEvent<{ format: Exclude<ModelFormat, '3mf'>; buffer: ArrayBuffer }>) => {
  const { format, buffer } = event.data;
  try {
    const model = format === 'stl' ? parseStl(buffer) : parseObj(buffer);
    self.postMessage({ model }, { transfer: transferables(model) });
  } catch (error) {
    self.postMessage({ error: error instanceof Error ? error.message : String(error) });
  }
};
