import { useSyncExternalStore } from "react";

type Locale = "en" | "zh";

const en = {
  "nav.home": "Account home",
  "nav.compute": "Compute",
  "nav.storage": "Storage and databases",
  "nav.ai": "AI",
  "nav.manage": "Manage account",
  "nav.workers": "Workers",
  "nav.observability": "Observability",
  "nav.durableObjects": "Durable Objects",
  "nav.queues": "Queues",
  "nav.workflows": "Workflows",
  "nav.kv": "KV",
  "nav.d1": "D1",
  "nav.r2": "R2",
  "nav.vectorize": "Vectorize",
  "nav.aiSearch": "AI Search",
  "nav.explorer": "API Explorer",
  "nav.platform": "Platform",
  "shell.searchNav": "Search navigation",
  "shell.switchInstance": "Switch instance",
  "shell.searchInstances": "Search instances",
  "shell.commandPalette": "Command palette",
  "shell.systemStatus": "System status",
  "shell.support": "Support",
  "shell.signOut": "Sign out",
  "shell.github": "GitHub",
  "shell.docs": "Documentation",
  "shell.lightMode": "Light mode",
  "shell.darkMode": "Dark mode",
  "shell.autoMode": "Auto mode",
  "shell.language": "Language",
  "shell.noPages": "No matching pages.",
  "common.refresh": "Refresh",
  "common.cancel": "Cancel",
  "common.save": "Save",
  "common.delete": "Delete",
  "common.create": "Create",
  "common.close": "Close",
  "common.search": "Search",
  "common.copy": "Copy",
  "common.copied": "Copied",
  "login.title": "Log in to open-compute",
  "login.tokenLabel": "Admin token",
  "login.submit": "Continue",
  "login.verifying": "Verifying…",
} as const;

export type TranslationKey = keyof typeof en;

const zh: Record<TranslationKey, string> = {
  "nav.home": "账户首页",
  "nav.compute": "计算",
  "nav.storage": "存储与数据库",
  "nav.ai": "AI",
  "nav.manage": "管理账户",
  "nav.workers": "Workers",
  "nav.observability": "可观测性",
  "nav.durableObjects": "Durable Objects",
  "nav.queues": "Queues",
  "nav.workflows": "Workflows",
  "nav.kv": "KV",
  "nav.d1": "D1",
  "nav.r2": "R2",
  "nav.vectorize": "Vectorize",
  "nav.aiSearch": "AI Search",
  "nav.explorer": "API 浏览器",
  "nav.platform": "平台状态",
  "shell.searchNav": "搜索导航",
  "shell.switchInstance": "切换实例",
  "shell.searchInstances": "搜索实例",
  "shell.commandPalette": "命令面板",
  "shell.systemStatus": "系统状态",
  "shell.support": "支持",
  "shell.signOut": "退出登录",
  "shell.github": "GitHub",
  "shell.docs": "文档",
  "shell.lightMode": "浅色模式",
  "shell.darkMode": "深色模式",
  "shell.autoMode": "跟随系统",
  "shell.language": "语言",
  "shell.noPages": "没有匹配的页面。",
  "common.refresh": "刷新",
  "common.cancel": "取消",
  "common.save": "保存",
  "common.delete": "删除",
  "common.create": "创建",
  "common.close": "关闭",
  "common.search": "搜索",
  "common.copy": "复制",
  "common.copied": "已复制",
  "login.title": "登录 open-compute",
  "login.tokenLabel": "管理员令牌",
  "login.submit": "继续",
  "login.verifying": "验证中…",
};

const dictionaries: Record<Locale, Record<TranslationKey, string>> = { en, zh };

let currentLocale: Locale = "en";
const listeners = new Set<() => void>();

function emit(): void {
  for (const listener of listeners) {
    listener();
  }
}

function setLocale(locale: Locale): void {
  if (currentLocale === locale) return;
  currentLocale = locale;
  if (typeof document !== "undefined") {
    document.documentElement.lang = locale;
  }
  emit();
}

function toggleLocale(): void {
  setLocale(currentLocale === "en" ? "zh" : "en");
}

const i18nStore = {
  getSnapshot(): Locale {
    return currentLocale;
  },
  subscribe(listener: () => void): () => void {
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
    };
  },
};

export function useI18n() {
  const locale = useSyncExternalStore(
    i18nStore.subscribe,
    i18nStore.getSnapshot,
    i18nStore.getSnapshot,
  );
  return {
    locale,
    setLocale,
    toggleLocale,
    t: (key: TranslationKey) => dictionaries[locale][key],
  };
}
