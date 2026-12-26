import type { TrackedContext } from "./types.js";

function deferred(): { promise: Promise<void>; resolve: () => void } {
  let resolve: () => void = () => {};
  const promise = new Promise<void>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

function wrapRootStream(
  stream: ReadableStream<Uint8Array>,
  done: () => void,
): ReadableStream<Uint8Array> {
  const reader = stream.getReader();
  let finished = false;
  const finish = () => {
    if (!finished) {
      finished = true;
      done();
    }
  };
  return new ReadableStream<Uint8Array>({
    async pull(controller) {
      try {
        const part = await reader.read();
        if (part.done) {
          finish();
          controller.close();
        } else controller.enqueue(part.value);
      } catch (error) {
        finish();
        controller.error(error);
      }
    },
    async cancel(reason) {
      try {
        await reader.cancel(reason);
      } finally {
        finish();
      }
    },
  });
}

function wrapRootWritable(
  stream: WritableStream<unknown>,
  done: () => void,
): WritableStream<unknown> {
  const writer = stream.getWriter();
  let finished = false;
  const finish = () => {
    if (!finished) {
      finished = true;
      done();
    }
  };
  writer.closed.then(finish, finish);
  return new WritableStream<unknown>({
    write(chunk) {
      return writer.write(chunk);
    },
    async close() {
      try {
        await writer.close();
      } finally {
        finish();
      }
    },
    async abort(reason) {
      try {
        await writer.abort(reason);
      } finally {
        finish();
      }
    },
  });
}

export function resultDrain(value: unknown): {
  value: unknown;
  drained: Promise<void>;
  handoffWebSocket: boolean;
} {
  if (value instanceof Response) {
    if (value.webSocket) {
      return {
        value,
        drained: Promise.resolve(),
        handoffWebSocket: true,
      };
    }
    if (!value.body) {
      return {
        value,
        drained: Promise.resolve(),
        handoffWebSocket: false,
      };
    }
    const end = deferred();
    return {
      value: new Response(wrapRootStream(value.body, end.resolve), value),
      drained: end.promise,
      handoffWebSocket: false,
    };
  }
  if (value instanceof ReadableStream) {
    const end = deferred();
    return {
      value: wrapRootStream(value, end.resolve),
      drained: end.promise,
      handoffWebSocket: false,
    };
  }
  if (value instanceof WritableStream) {
    const end = deferred();
    return {
      value: wrapRootWritable(value, end.resolve),
      drained: end.promise,
      handoffWebSocket: false,
    };
  }
  if (value instanceof Request) {
    if (!value.body)
      return { value, drained: Promise.resolve(), handoffWebSocket: false };
    const end = deferred();
    return {
      value: new Request(value, {
        body: wrapRootStream(value.body, end.resolve),
      }),
      drained: end.promise,
      handoffWebSocket: false,
    };
  }
  return { value, drained: Promise.resolve(), handoffWebSocket: false };
}

export function scheduleRootCompletion(
  tracked?: TrackedContext,
  drained: Promise<void> = Promise.resolve(),
): void {
  if (!tracked) return;
  const completion = drained
    .then(() => drainTrackedTasks(tracked))
    .catch(() => undefined);
  tracked.extendLifetime(completion);
}

export async function drainTrackedTasks(
  tracked: TrackedContext,
): Promise<void> {
  let consumed = 0;
  while (consumed < tracked.tasks.length) {
    const pending = tracked.tasks.slice(consumed);
    consumed = tracked.tasks.length;
    await Promise.allSettled(pending);
  }
}

export function rootResult(raw: unknown, tracked?: TrackedContext): unknown {
  if (raw instanceof Promise) {
    return raw.then(
      (value) => {
        const result = resultDrain(value);
        scheduleRootCompletion(tracked, result.drained);
        return result.value;
      },
      (error) => {
        scheduleRootCompletion(tracked);
        throw error;
      },
    );
  }
  const result = resultDrain(raw);
  scheduleRootCompletion(tracked, result.drained);
  return result.value;
}
