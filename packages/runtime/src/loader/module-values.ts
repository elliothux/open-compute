import type { RuntimeModule } from "./protocol.js";

type Uint8ArrayWithBase64 = Uint8ArrayConstructor & {
  fromBase64?: (input: string) => Uint8Array<ArrayBuffer>;
};

// Multiple of 4 base64 chars -> 36 KiB decoded per slice, avoiding a full-bundle
// intermediate binary string from `atob()` on 64 MiB Wasm/data modules.
const BASE64_CHUNK_CHARS = 48 * 1024;

export function bytes(base64: string): Uint8Array<ArrayBuffer> {
  const ctor = Uint8Array as Uint8ArrayWithBase64;
  if (typeof ctor.fromBase64 === "function") {
    return ctor.fromBase64(base64);
  }
  const len = base64.length;
  if (len === 0) return new Uint8Array(0);
  if (len % 4 !== 0) {
    const binary = atob(base64);
    const value = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i++) value[i] = binary.charCodeAt(i);
    return value;
  }
  let padding = 0;
  if (base64.charCodeAt(len - 1) === 61) padding += 1;
  if (base64.charCodeAt(len - 2) === 61) padding += 1;
  const decodedLength = (len / 4) * 3 - padding;
  const value = new Uint8Array(decodedLength);
  let outOffset = 0;
  for (let offset = 0; offset < len; offset += BASE64_CHUNK_CHARS) {
    const end = Math.min(offset + BASE64_CHUNK_CHARS, len);
    const binary = atob(base64.slice(offset, end));
    for (let i = 0; i < binary.length; i++) {
      value[outOffset++] = binary.charCodeAt(i);
    }
  }
  return outOffset === decodedLength ? value : value.slice(0, outOffset);
}

export function moduleValue(module: RuntimeModule): WorkerLoaderModule {
  const raw = bytes(module.bytesBase64);
  switch (module.type) {
    case "esModule":
      return {
        js: new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(
          raw,
        ),
      };
    case "commonJsModule":
      return {
        cjs: new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(
          raw,
        ),
      };
    case "python":
      return {
        py: new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(
          raw,
        ),
      };
    case "text":
      return {
        text: new TextDecoder("utf-8", {
          fatal: true,
          ignoreBOM: false,
        }).decode(raw),
      };
    case "json":
      return {
        json: JSON.parse(
          new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(
            raw,
          ),
        ),
      };
    case "data":
      return { data: raw.buffer };
    case "wasm":
      return { wasm: raw };
    default:
      throw new Error("unsupported module representation");
  }
}
