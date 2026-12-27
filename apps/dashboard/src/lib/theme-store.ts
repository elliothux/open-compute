import { useEffect, useSyncExternalStore } from "react";

type ThemeMode = "system" | "light" | "dark";
type ResolvedTheme = "light" | "dark";

interface ThemeSnapshot {
  mode: ThemeMode;
  resolved: ResolvedTheme;
}

function systemPrefersDark(): boolean {
  if (
    typeof window === "undefined" ||
    typeof window.matchMedia !== "function"
  ) {
    return false;
  }
  return window.matchMedia("(prefers-color-scheme: dark)").matches;
}

function resolveMode(mode: ThemeMode): ResolvedTheme {
  if (mode === "system") {
    return systemPrefersDark() ? "dark" : "light";
  }
  return mode;
}

let snapshot: ThemeSnapshot = {
  mode: "system",
  resolved: resolveMode("system"),
};

const listeners = new Set<() => void>();

function emit(): void {
  for (const listener of listeners) {
    listener();
  }
}

function applyThemeToDocument(resolved: ResolvedTheme): void {
  if (typeof document === "undefined") return;
  document.documentElement.dataset.theme = resolved;
  document.documentElement.dataset.mode = resolved;
}

function setThemeMode(mode: ThemeMode): void {
  const resolved = resolveMode(mode);
  snapshot = { mode, resolved };
  applyThemeToDocument(resolved);
  emit();
}

function cycleThemeMode(): void {
  const next: ThemeMode =
    snapshot.mode === "light"
      ? "dark"
      : snapshot.mode === "dark"
        ? "system"
        : "light";
  setThemeMode(next);
}

const themeStore = {
  getSnapshot(): ThemeSnapshot {
    return snapshot;
  },
  subscribe(listener: () => void): () => void {
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
    };
  },
};

export function useTheme() {
  const current = useSyncExternalStore(
    themeStore.subscribe,
    themeStore.getSnapshot,
    themeStore.getSnapshot,
  );
  return {
    mode: current.mode,
    resolved: current.resolved,
    setMode: setThemeMode,
    cycleMode: cycleThemeMode,
  };
}

export function ThemeSync() {
  const { mode, resolved } = useTheme();

  useEffect(() => {
    applyThemeToDocument(resolved);
  }, [resolved]);

  useEffect(() => {
    if (
      mode !== "system" ||
      typeof window === "undefined" ||
      typeof window.matchMedia !== "function"
    ) {
      return;
    }
    const query = window.matchMedia("(prefers-color-scheme: dark)");
    const onChange = () => {
      const nextResolved = query.matches ? "dark" : "light";
      snapshot = { mode: "system", resolved: nextResolved };
      applyThemeToDocument(nextResolved);
      emit();
    };
    query.addEventListener("change", onChange);
    return () => query.removeEventListener("change", onChange);
  }, [mode]);

  return null;
}
