import { useMemo, useSyncExternalStore } from "react";
import { formatApiError } from "./management-client";

export type ToastTone = "info" | "success" | "warning" | "danger";

export interface ToastItem {
  id: string;
  tone: ToastTone;
  title: string;
  description?: string;
}

let toasts: readonly ToastItem[] = [];
const listeners = new Set<() => void>();
const timers = new Map<string, ReturnType<typeof setTimeout>>();

function emit(): void {
  for (const listener of listeners) {
    listener();
  }
}

export function dismissToast(id: string): void {
  const timer = timers.get(id);
  if (timer !== undefined) {
    clearTimeout(timer);
    timers.delete(id);
  }
  toasts = toasts.filter((item) => item.id !== id);
  emit();
}

function pushToast(
  toast: Omit<ToastItem, "id"> & { durationMs?: number },
): string {
  const id = crypto.randomUUID();
  const next: ToastItem = {
    id,
    tone: toast.tone,
    title: toast.title,
    ...(toast.description !== undefined
      ? { description: toast.description }
      : {}),
  };
  toasts = [...toasts.slice(-4), next];
  emit();
  const duration = toast.durationMs ?? 5_000;
  if (duration > 0) {
    timers.set(
      id,
      setTimeout(() => {
        dismissToast(id);
      }, duration),
    );
  }
  return id;
}

const toastStore = {
  getSnapshot(): readonly ToastItem[] {
    return toasts;
  },
  subscribe(listener: () => void): () => void {
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
    };
  },
};

export function useToasts(): readonly ToastItem[] {
  return useSyncExternalStore(
    toastStore.subscribe,
    toastStore.getSnapshot,
    toastStore.getSnapshot,
  );
}

export function useMutationFeedback() {
  return useMemo(
    () => ({
      success(title: string, description?: string) {
        pushToast({
          tone: "success",
          title,
          ...(description !== undefined ? { description } : {}),
        });
      },
      info(title: string, description?: string) {
        pushToast({
          tone: "info",
          title,
          ...(description !== undefined ? { description } : {}),
        });
      },
      failure(error: unknown, fallback = "The request failed.") {
        pushToast({
          tone: "danger",
          title: formatApiError(error, fallback),
          durationMs: 7_000,
        });
      },
    }),
    [],
  );
}
