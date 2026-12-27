import { WorkerEntrypoint } from "cloudflare:workers";
import wasmModule from "./math.wasm";

function instantiate(scale = 2) {
  const recorded = [];
  const instance = new WebAssembly.Instance(wasmModule, {
    env: {
      host_scale(value) {
        return Math.imul(value, scale);
      },
      host_record(value) {
        recorded.push(value);
      },
    },
  });
  return { exports: instance.exports, recorded };
}

export default class WasmWorker extends WorkerEntrypoint {
  wasmCompute(a, b, scale = 3) {
    const { exports, recorded } = instantiate(scale);
    const sum = exports.add(a, b);
    const scaled = exports.scaled_sum(a, b);
    return {
      language: "wasm",
      revision: this.env.REVISION ?? "v1",
      sum,
      scaled,
      recorded,
    };
  }

  async fetch(request) {
    const url = new URL(request.url);
    const revision = this.env.REVISION ?? "v1";

    if (url.pathname === "/health") {
      return Response.json({
        ok: true,
        language: "wasm",
        revision,
        isWebAssemblyModule: wasmModule instanceof WebAssembly.Module,
      });
    }

    if (url.pathname === "/compute") {
      const a = Number(url.searchParams.get("a") ?? "19");
      const b = Number(url.searchParams.get("b") ?? "23");
      const scale = Number(url.searchParams.get("scale") ?? "3");
      const text = url.searchParams.get("text") ?? "open-compute-wasm";
      const { exports, recorded } = instantiate(scale);
      const sum = exports.add(a, b);
      const scaled = exports.scaled_sum(a, b);

      const bytes = new TextEncoder().encode(text);
      const ptr = exports.scratch_ptr();
      const cap = exports.scratch_len();
      if (bytes.length > cap) {
        return new Response("payload exceeds scratch buffer", { status: 413 });
      }
      new Uint8Array(exports.memory.buffer, ptr, bytes.length).set(bytes);
      const checksum = exports.fnv1a_checksum(ptr, bytes.length) >>> 0;

      return Response.json({
        language: "wasm",
        revision,
        isWebAssemblyModule: wasmModule instanceof WebAssembly.Module,
        sum,
        scaled,
        recorded,
        checksum,
      });
    }

    if (url.pathname === "/memory") {
      const pages = Number(url.searchParams.get("pages") ?? "1");
      const { exports } = instantiate(1);
      const beforeBytes = exports.memory.buffer.byteLength;
      const prevPages = exports.grow_pages(pages);
      const afterBytes = exports.memory.buffer.byteLength;
      return Response.json({
        pages,
        prevPages,
        grew: prevPages >= 0,
        beforeBytes,
        afterBytes,
      });
    }

    if (url.pathname === "/bindings") {
      const { exports } = instantiate(5);
      const computed = exports.scaled_sum(4, 5);
      const key = `wasm:${revision}`;
      await this.env.KV.put(key, String(computed));
      const kvValue = await this.env.KV.get(key);

      await this.env.DB.prepare(
        "CREATE TABLE IF NOT EXISTS wasm_items (id TEXT PRIMARY KEY, score INTEGER NOT NULL)",
      ).run();
      await this.env.DB.prepare(
        "INSERT OR REPLACE INTO wasm_items (id, score) VALUES (?1, ?2)",
      )
        .bind(key, computed)
        .run();
      const d1Row = await this.env.DB.prepare(
        "SELECT id, score FROM wasm_items WHERE id = ?1",
      )
        .bind(key)
        .first();

      await this.env.BUCKET.put(key, `wasm-r2:${computed}`);
      const r2Obj = await this.env.BUCKET.get(key);
      const r2Value = r2Obj ? await r2Obj.text() : null;

      return Response.json({
        computed,
        kvValue,
        d1Row,
        r2Value,
      });
    }

    if (url.pathname === "/trap") {
      console.error("wasm-worker-intentional-trap");
      const { exports } = instantiate(1);
      exports.trigger_trap();
      return new Response("unreachable");
    }

    if (url.pathname === "/trap-caught") {
      const { exports } = instantiate(1);
      try {
        exports.trigger_trap();
        return Response.json({ trapped: false });
      } catch (error) {
        return Response.json({
          trapped: true,
          name: error?.name ?? "Error",
          message: String(error?.message ?? error),
        });
      }
    }

    return new Response("not found", { status: 404 });
  }
}
