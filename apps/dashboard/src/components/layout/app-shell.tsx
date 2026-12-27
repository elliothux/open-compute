import { Popover } from "@base-ui/react/popover";
import {
  IconActivity,
  IconApi,
  IconArrowUpRight,
  IconBrandGithub,
  IconBrightness,
  IconCheck,
  IconChevronRight,
  IconCommand,
  IconHome,
  IconLanguage,
  IconLayoutSidebarLeftCollapse,
  IconLifebuoy,
  IconLogout,
  IconMenu2,
  IconMoon,
  IconPlayerPlay,
  IconPlayerStop,
  IconPlus,
  IconRefresh,
  IconRocket,
  IconSelector,
  IconServer,
  IconSun,
  IconTemplate,
  IconX,
} from "@tabler/icons-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate, useRouterState } from "@tanstack/react-router";
import {
  useEffect,
  useMemo,
  useState,
  type ComponentType,
  type ReactNode,
} from "react";
import { useI18n, type TranslationKey } from "../../lib/i18n-store";
import {
  supportedProducts,
  useDetailBreadcrumb,
  type SupportedProductGroup,
} from "../../lib/navigation-store";
import {
  clearPostLoginPath,
  consumePostLoginPath,
  controlDaemonInstance,
  listAllAccounts,
  listDaemonInstances,
  useAuth,
} from "../../lib/operator-auth";
import { queryKeys } from "../../lib/query-keys";
import { useTheme } from "../../lib/theme-store";
import { useMutationFeedback } from "../../lib/toast-store";
import { BrandLogo } from "../brand-logo";
import { productIcon, type ProductIconProps } from "../product-icon";
import { Badge } from "../ui/badge";
import { Button } from "../ui/button";
import { cn } from "../ui/cn";
import { CodeViewer } from "../ui/code-viewer";
import { Dialog } from "../ui/dialog";
import { SearchInput } from "../ui/input";

type NavIcon = ComponentType<ProductIconProps>;

interface NavItem {
  to: string;
  labelKey?: TranslationKey;
  labels?: { en: string; zh: string };
  fallbackLabel: string;
  icon: NavIcon;
}

interface NavGroup {
  labelKey: TranslationKey | null;
  items: NavItem[];
}

function resolveNavLabel(
  item: NavItem,
  locale: "en" | "zh",
  t: (key: TranslationKey) => string,
): string {
  if (item.labelKey) return t(item.labelKey);
  if (item.labels) return item.labels[locale];
  return item.fallbackLabel;
}

const navGroups: NavGroup[] = [
  {
    labelKey: null,
    items: [
      {
        to: "/",
        labelKey: "nav.home",
        fallbackLabel: "Account home",
        icon: IconHome,
      },
    ],
  },
  ...(
    [
      ["Compute", "nav.compute"],
      ["Storage and databases", "nav.storage"],
      ["AI", "nav.ai"],
    ] as const satisfies readonly (readonly [
      SupportedProductGroup,
      TranslationKey,
    ])[]
  ).map(([group, labelKey]): NavGroup => {
    const productItems: NavItem[] = supportedProducts
      .filter((product) => product.group === group)
      .map((product) => ({
        to: product.href,
        labelKey: productLabelKey(product.href),
        fallbackLabel: product.name,
        icon: productIcon(product.icon),
      }));
    if (group === "Compute") {
      productItems.splice(
        1,
        0,
        {
          to: "/deploy",
          labels: { en: "Deploy", zh: "部署" },
          fallbackLabel: "Deploy",
          icon: IconRocket,
        },
        {
          to: "/templates",
          labels: { en: "Templates", zh: "模板目录" },
          fallbackLabel: "Templates",
          icon: IconTemplate,
        },
        {
          to: "/observability",
          labelKey: "nav.observability",
          fallbackLabel: "Observability",
          icon: IconActivity,
        },
      );
    }
    return { labelKey, items: productItems };
  }),
  {
    labelKey: "nav.manage",
    items: [
      {
        to: "/explorer",
        labelKey: "nav.explorer",
        fallbackLabel: "API Explorer",
        icon: IconApi,
      },
      {
        to: "/platform",
        labelKey: "nav.platform",
        fallbackLabel: "Platform",
        icon: IconServer,
      },
    ],
  },
];

function productLabelKey(href: string): TranslationKey {
  switch (href) {
    case "/workers":
      return "nav.workers";
    case "/durable-objects":
      return "nav.durableObjects";
    case "/queues":
      return "nav.queues";
    case "/workflows":
      return "nav.workflows";
    case "/kv":
      return "nav.kv";
    case "/d1":
      return "nav.d1";
    case "/r2":
      return "nav.r2";
    case "/vectorize":
      return "nav.vectorize";
    case "/ai-search":
      return "nav.aiSearch";
    default:
      return "nav.home";
  }
}

const allNavItems = navGroups.flatMap((group) => group.items);

function isRouteActive(pathname: string, target: string): boolean {
  return (
    pathname === target || (target !== "/" && pathname.startsWith(`${target}/`))
  );
}

export function AppShell({ children }: { children: ReactNode }) {
  const { token, client, instanceId, switchInstance, signOut } = useAuth();
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const feedback = useMutationFeedback();
  const { mode, cycleMode } = useTheme();
  const { locale, toggleLocale, t } = useI18n();
  const detailBreadcrumb = useDetailBreadcrumb();
  const pathname = useRouterState({
    select: (state) => state.location.pathname,
  });

  const [sidebarOpen, setSidebarOpen] = useState(true);
  const [mobileMenuPath, setMobileMenuPath] = useState<string | null>(null);
  const mobileMenuOpen = mobileMenuPath === pathname;
  const setMobileMenuOpen = (open: boolean) =>
    setMobileMenuPath(open ? pathname : null);
  const [navSearch, setNavSearch] = useState("");
  const [instanceMenuOpen, setInstanceMenuOpen] = useState(false);
  const [instanceSearch, setInstanceSearch] = useState("");
  const [createInstanceOpen, setCreateInstanceOpen] = useState(false);
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [paletteQuery, setPaletteQuery] = useState("");

  const accounts = useQuery({
    queryKey: queryKeys.accounts(instanceId),
    queryFn: ({ signal }) => listAllAccounts(client!, signal),
    enabled: client !== null,
  });

  const daemonInstances = useQuery({
    queryKey: queryKeys.daemonInstances(instanceId),
    queryFn: ({ signal }) => listDaemonInstances(token!, signal),
    enabled: token !== null && instanceMenuOpen,
    retry: false,
  });

  const daemonControl = useMutation({
    mutationFn: ({
      targetId,
      action,
    }: {
      targetId: string;
      action: "start" | "stop";
    }) => controlDaemonInstance(token!, targetId, action),
    onSuccess: async (_result, { targetId, action }) => {
      await Promise.all([
        queryClient.invalidateQueries({
          queryKey: queryKeys.daemonInstances(instanceId),
        }),
        queryClient.invalidateQueries({
          queryKey: queryKeys.accounts(instanceId),
        }),
      ]);
      feedback.success(`Requested ${action} for ${targetId}.`);
    },
    onError: (error) =>
      feedback.failure(error, "Unable to update instance state."),
  });

  useEffect(() => {
    if (!accounts.isSuccess || accounts.isFetching) return;
    const list = accounts.data ?? [];
    if (list.length === 0) {
      if (instanceId !== null) {
        void switchInstance(null, queryClient).then(() =>
          navigate({ to: "/", replace: true }),
        );
      }
      return;
    }
    if (instanceId && list.some((account) => account.id === instanceId)) {
      return;
    }
    const fallback = list[0]?.id;
    if (!fallback) return;
    void switchInstance(fallback, queryClient).then(() =>
      navigate({ to: "/", replace: true }),
    );
  }, [
    accounts.data,
    accounts.isFetching,
    accounts.isSuccess,
    instanceId,
    navigate,
    queryClient,
    switchInstance,
  ]);

  const selectedAccount = accounts.data?.find(
    (account) => account.id === instanceId,
  );
  const daemonById = useMemo(
    () =>
      new Map(
        (daemonInstances.data ?? []).map((item) => [item.instance_id, item]),
      ),
    [daemonInstances.data],
  );

  const visibleAccounts = useMemo(() => {
    const needle = instanceSearch.trim().toLowerCase();
    return (accounts.data ?? []).filter(
      (account) =>
        !needle ||
        account.name.toLowerCase().includes(needle) ||
        account.id.toLowerCase().includes(needle),
    );
  }, [accounts.data, instanceSearch]);

  const currentItem = allNavItems.find((item) =>
    isRouteActive(pathname, item.to),
  );

  useEffect(() => {
    const label = currentItem
      ? resolveNavLabel(currentItem, locale, t)
      : "open-compute";
    document.title = currentItem
      ? `${label} | open-compute`
      : "open-compute dashboard";
  }, [currentItem, locale, t]);

  useEffect(() => {
    if (!token) return;
    if (pathname === "/deploy" || pathname === "/templates") {
      clearPostLoginPath();
      return;
    }
    if (pathname !== "/") return;
    const restored = consumePostLoginPath();
    if (!restored) return;
    if (restored.to === "/deploy") {
      void navigate({ to: "/deploy", search: restored.search, replace: true });
    } else {
      void navigate({
        to: "/templates",
        search: restored.search,
        replace: true,
      });
    }
  }, [navigate, pathname, token]);

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
        event.preventDefault();
        setPaletteOpen((open) => !open);
        setPaletteQuery("");
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  async function handleSignOut() {
    await signOut();
    queryClient.clear();
    window.location.replace(`${import.meta.env.BASE_URL}login`);
  }

  async function handleSelectInstance(nextId: string) {
    setInstanceMenuOpen(false);
    if (nextId === instanceId) return;
    await switchInstance(nextId, queryClient);
    await navigate({ to: "/" });
  }

  const detailSegments =
    currentItem && pathname !== currentItem.to
      ? decodeURIComponent(pathname.slice(currentItem.to.length + 1)).split("/")
      : [];
  const createLabel =
    detailSegments[0] === "new"
      ? (
          {
            "/workers": "Create Worker",
            "/d1": "Create database",
            "/queues": "Create queue",
            "/r2": "Create bucket",
            "/workflows": "Create workflow",
            "/ai-search": "Create AI Search",
          } as Record<string, string>
        )[currentItem?.to ?? ""]
      : undefined;
  const detailFromPath =
    createLabel ??
    (currentItem?.to === "/ai-search" && detailSegments[0] === "namespace"
      ? detailSegments[1]
      : currentItem?.to === "/ai-search" && detailSegments.length > 1
        ? detailSegments[1]
        : detailSegments[0]);
  const detailName =
    detailBreadcrumb?.path === pathname
      ? detailBreadcrumb.name
      : detailFromPath;
  const r2ObjectKey =
    currentItem?.to === "/r2" &&
    detailSegments[1] === "objects" &&
    detailSegments.at(-1) === "details"
      ? detailSegments.slice(2, -1).join("/")
      : null;

  const navNeedle = navSearch.trim().toLowerCase();

  const paletteCommands = useMemo(() => {
    const base = allNavItems.map((item) => ({
      id: item.to,
      label: resolveNavLabel(item, locale, t),
      subtitle: item.to,
      icon: item.icon,
      run: () => void navigate({ to: item.to }),
    }));
    const quick = [
      {
        id: "action-deploy-git",
        label: "Deploy from Git repository",
        subtitle: "/deploy",
        icon: IconRocket,
        run: () => void navigate({ to: "/deploy" }),
      },
      {
        id: "action-browse-templates",
        label: "Browse template catalog",
        subtitle: "/templates",
        icon: IconTemplate,
        run: () => void navigate({ to: "/templates" }),
      },
      {
        id: "action-create-worker",
        label: "Create Worker",
        subtitle: "/workers/new",
        icon: IconPlus,
        run: () => void navigate({ to: "/workers/new" }),
      },
      {
        id: "action-theme",
        label: `Switch theme (${mode})`,
        subtitle: "Cycle light / dark / system",
        icon: mode === "dark" ? IconMoon : IconSun,
        run: () => cycleMode(),
      },
      {
        id: "action-lang",
        label: `Switch language (${locale === "en" ? "中文" : "English"})`,
        subtitle: "Toggle EN / ZH UI labels",
        icon: IconLanguage,
        run: () => toggleLocale(),
      },
    ];
    const query = paletteQuery.trim().toLowerCase();
    return [...base, ...quick].filter(
      (entry) =>
        !query ||
        entry.label.toLowerCase().includes(query) ||
        entry.subtitle.toLowerCase().includes(query),
    );
  }, [cycleMode, locale, mode, navigate, paletteQuery, t, toggleLocale]);

  const ThemeIcon =
    mode === "light" ? IconSun : mode === "dark" ? IconMoon : IconBrightness;
  const themeLabel =
    mode === "light"
      ? t("shell.lightMode")
      : mode === "dark"
        ? t("shell.darkMode")
        : t("shell.autoMode");

  const renderSidebarBody = (compact = false) => (
    <div className="bg-surface flex h-full min-h-0 flex-col">
      <div className="border-line border-b px-3 py-3">
        <Popover.Root
          open={instanceMenuOpen}
          onOpenChange={(open) => {
            setInstanceMenuOpen(open);
            if (!open) setInstanceSearch("");
          }}
        >
          <Popover.Trigger
            aria-label={t("shell.switchInstance")}
            className="hover:bg-subtle focus-visible:outline-accent flex h-9 w-full cursor-pointer items-center gap-2 rounded-lg px-2 text-left text-sm transition-colors focus-visible:outline-2"
          >
            <BrandLogo variant="mark" className="size-6 shrink-0" />
            {!compact ? (
              <>
                <span className="text-fg min-w-0 flex-1 truncate font-medium">
                  {selectedAccount?.name ?? instanceId ?? "Select instance"}
                </span>
                <IconSelector size={15} className="text-fg-muted shrink-0" />
              </>
            ) : null}
          </Popover.Trigger>
          <Popover.Portal>
            <Popover.Positioner sideOffset={8} align="start" className="z-[60]">
              <Popover.Popup className="border-line bg-elevated w-80 overflow-hidden rounded-xl border shadow-xl outline-none">
                <Popover.Title className="sr-only">
                  {t("shell.switchInstance")}
                </Popover.Title>
                <div className="border-line border-b p-2.5">
                  <SearchInput
                    aria-label={t("shell.searchInstances")}
                    placeholder={t("shell.searchInstances")}
                    value={instanceSearch}
                    onChange={setInstanceSearch}
                    autoFocus
                  />
                </div>
                <div
                  role="listbox"
                  aria-label="Instances"
                  className="max-h-72 overflow-y-auto p-1.5"
                >
                  {accounts.isLoading ? (
                    <p className="text-fg-muted px-3 py-2 text-xs">
                      Loading instances…
                    </p>
                  ) : visibleAccounts.length > 0 ? (
                    visibleAccounts.map((account) => {
                      const daemon = daemonById.get(account.id);
                      const isSelected = account.id === instanceId;
                      return (
                        <div
                          key={account.id}
                          className="hover:bg-subtle flex items-center gap-1 rounded-lg"
                        >
                          <button
                            type="button"
                            role="option"
                            aria-selected={isSelected}
                            onClick={() =>
                              void handleSelectInstance(account.id)
                            }
                            className="flex min-w-0 flex-1 cursor-pointer items-start gap-2 rounded-lg px-2.5 py-2 text-left text-sm"
                          >
                            <span className="min-w-0 flex-1">
                              <span className="flex items-center gap-2">
                                <span className="text-fg truncate font-medium">
                                  {account.name}
                                </span>
                                {daemon ? (
                                  <Badge
                                    tone={
                                      daemon.state === "running"
                                        ? "success"
                                        : "neutral"
                                    }
                                  >
                                    {daemon.state}
                                  </Badge>
                                ) : null}
                              </span>
                              <code className="text-fg-muted block truncate text-xs">
                                {account.id}
                              </code>
                            </span>
                            {isSelected ? (
                              <IconCheck
                                size={15}
                                className="text-accent mt-0.5 shrink-0"
                                aria-hidden="true"
                              />
                            ) : null}
                          </button>
                          {daemon ? (
                            <Button
                              variant="ghost"
                              size="icon"
                              disabled={daemonControl.isPending}
                              aria-label={
                                daemon.state === "running"
                                  ? `Stop ${account.name}`
                                  : `Start ${account.name}`
                              }
                              onClick={() =>
                                daemonControl.mutate({
                                  targetId: account.id,
                                  action:
                                    daemon.state === "running"
                                      ? "stop"
                                      : "start",
                                })
                              }
                            >
                              {daemon.state === "running" ? (
                                <IconPlayerStop size={14} />
                              ) : (
                                <IconPlayerPlay size={14} />
                              )}
                            </Button>
                          ) : null}
                        </div>
                      );
                    })
                  ) : (
                    <p className="text-fg-muted px-3 py-2 text-xs">
                      No matching instances.
                    </p>
                  )}
                </div>
                <div className="border-line border-t p-1.5">
                  <button
                    type="button"
                    onClick={() => {
                      setInstanceMenuOpen(false);
                      setCreateInstanceOpen(true);
                    }}
                    className="text-fg hover:bg-subtle flex w-full cursor-pointer items-center gap-2 rounded-lg px-2.5 py-2 text-left text-sm font-medium"
                  >
                    <IconPlus size={15} />
                    Create instance
                  </button>
                </div>
              </Popover.Popup>
            </Popover.Positioner>
          </Popover.Portal>
        </Popover.Root>
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto p-3">
        {!compact ? (
          <div className="mb-3">
            <SearchInput
              aria-label={t("shell.searchNav")}
              placeholder={t("shell.searchNav")}
              value={navSearch}
              onChange={setNavSearch}
            />
          </div>
        ) : null}

        <nav aria-label="Primary navigation" className="grid gap-4">
          {navGroups.map((group) => {
            const matching = group.items.filter((item) => {
              if (!navNeedle) return true;
              const translated = resolveNavLabel(item, locale, t).toLowerCase();
              return (
                translated.includes(navNeedle) ||
                item.fallbackLabel.toLowerCase().includes(navNeedle)
              );
            });
            if (matching.length === 0) return null;
            return (
              <div key={group.labelKey ?? "root"} className="grid gap-1">
                {group.labelKey && !compact ? (
                  <div className="text-fg-muted px-2.5 pb-1 text-[11px] font-semibold tracking-wider uppercase">
                    {t(group.labelKey)}
                  </div>
                ) : null}
                {matching.map((item) => {
                  const Icon = item.icon;
                  const active = isRouteActive(pathname, item.to);
                  const label = resolveNavLabel(item, locale, t);
                  return (
                    <Link
                      key={item.to}
                      to={item.to}
                      title={compact ? label : undefined}
                      className={cn(
                        "flex h-9 items-center gap-2.5 rounded-lg px-2.5 text-sm font-medium transition-colors",
                        active
                          ? "bg-accent-soft text-accent-text"
                          : "text-fg-secondary hover:bg-subtle hover:text-fg",
                        compact && "justify-center px-0",
                      )}
                    >
                      <Icon size={17} className="shrink-0" />
                      {!compact ? (
                        <span className="truncate">{label}</span>
                      ) : null}
                    </Link>
                  );
                })}
              </div>
            );
          })}
          {navNeedle &&
          !allNavItems.some(
            (item) =>
              resolveNavLabel(item, locale, t)
                .toLowerCase()
                .includes(navNeedle) ||
              item.fallbackLabel.toLowerCase().includes(navNeedle),
          ) ? (
            <p className="text-fg-muted px-2.5 py-2 text-xs">
              {t("shell.noPages")}
            </p>
          ) : null}
        </nav>
      </div>

      <div className="border-line grid gap-0.5 border-t p-2">
        <a
          href="https://github.com/elliothux/open-compute"
          target="_blank"
          rel="noreferrer"
          className={cn(
            "text-fg-secondary hover:bg-subtle hover:text-fg flex h-8 items-center gap-2.5 rounded-lg px-2.5 text-xs font-medium",
            compact && "justify-center px-0",
          )}
          title={t("shell.github")}
        >
          <IconBrandGithub size={16} className="shrink-0" />
          {!compact ? <span>{t("shell.github")}</span> : null}
        </a>
        <a
          href="https://open-compute.dev/docs/"
          target="_blank"
          rel="noreferrer"
          className={cn(
            "text-fg-secondary hover:bg-subtle hover:text-fg flex h-8 items-center gap-2.5 rounded-lg px-2.5 text-xs font-medium",
            compact && "justify-center px-0",
          )}
          title={t("shell.docs")}
        >
          <IconLifebuoy size={16} className="shrink-0" />
          {!compact ? <span>{t("shell.docs")}</span> : null}
        </a>
        <button
          type="button"
          onClick={toggleLocale}
          title={t("shell.language")}
          aria-label="Toggle language"
          className={cn(
            "text-fg-secondary hover:bg-subtle hover:text-fg flex h-8 cursor-pointer items-center gap-2.5 rounded-lg px-2.5 text-xs font-medium",
            compact && "justify-center px-0",
          )}
        >
          <IconLanguage size={16} className="shrink-0" />
          {!compact ? (
            <span>{locale === "en" ? "English / 中文" : "中文 / English"}</span>
          ) : null}
        </button>
        <button
          type="button"
          onClick={cycleMode}
          title={themeLabel}
          aria-label="Toggle theme"
          className={cn(
            "text-fg-secondary hover:bg-subtle hover:text-fg flex h-8 cursor-pointer items-center gap-2.5 rounded-lg px-2.5 text-xs font-medium",
            compact && "justify-center px-0",
          )}
        >
          <ThemeIcon size={16} className="shrink-0" />
          {!compact ? <span>{themeLabel}</span> : null}
        </button>
        <button
          type="button"
          onClick={() => void handleSignOut()}
          title={t("shell.signOut")}
          className={cn(
            "text-danger hover:bg-danger-soft flex h-8 cursor-pointer items-center gap-2.5 rounded-lg px-2.5 text-xs font-medium",
            compact && "justify-center px-0",
          )}
        >
          <IconLogout size={16} className="shrink-0" />
          {!compact ? <span>{t("shell.signOut")}</span> : null}
        </button>
      </div>
    </div>
  );

  return (
    <div className="bg-canvas flex h-dvh w-full overflow-hidden">
      <aside
        className={cn(
          "border-line hidden shrink-0 border-r transition-[width] duration-150 lg:block",
          sidebarOpen ? "w-64" : "w-15",
        )}
      >
        {renderSidebarBody(!sidebarOpen)}
      </aside>

      {mobileMenuOpen ? (
        <div className="fixed inset-0 z-50 flex lg:hidden">
          <button
            type="button"
            aria-label="Close navigation backdrop"
            className="fixed inset-0 bg-black/50"
            onClick={() => setMobileMenuOpen(false)}
          />
          <div className="border-line bg-surface relative z-10 flex h-full w-72 max-w-[85vw] flex-col border-r shadow-2xl">
            <div className="border-line flex items-center justify-between border-b px-4 py-3">
              <BrandLogo variant="wordmark" />
              <Button
                variant="ghost"
                size="icon"
                aria-label="Close navigation"
                onClick={() => setMobileMenuOpen(false)}
              >
                <IconX size={16} />
              </Button>
            </div>
            <div className="min-h-0 flex-1">{renderSidebarBody(false)}</div>
          </div>
        </div>
      ) : null}

      <div className="flex min-h-0 min-w-0 flex-1 flex-col overflow-y-auto">
        <header className="border-line bg-canvas/95 sticky top-0 z-20 flex h-14 shrink-0 items-center justify-between gap-2 border-b px-4 backdrop-blur-xs sm:px-6">
          <div className="flex min-w-0 items-center gap-2">
            <Button
              variant="ghost"
              size="icon"
              aria-label="Toggle navigation"
              onClick={() => {
                if (window.innerWidth < 1024) {
                  setMobileMenuOpen(!mobileMenuOpen);
                } else {
                  setSidebarOpen((open) => !open);
                }
              }}
            >
              <IconMenu2 size={18} className="lg:hidden" />
              <IconLayoutSidebarLeftCollapse
                size={18}
                className="hidden lg:block"
              />
            </Button>

            <nav
              aria-label="Breadcrumb"
              className="flex min-w-0 items-center gap-1.5 text-sm"
            >
              <Link
                to="/"
                className="text-fg-muted hover:text-fg hidden shrink-0 hover:underline sm:inline"
              >
                {t("nav.home")}
              </Link>
              {currentItem && currentItem.to !== "/" ? (
                <>
                  <IconChevronRight
                    size={13}
                    className="text-fg-muted hidden shrink-0 sm:block"
                    aria-hidden="true"
                  />
                  <Link
                    to={currentItem.to}
                    className="text-fg truncate font-medium hover:underline"
                  >
                    {resolveNavLabel(currentItem, locale, t)}
                  </Link>
                </>
              ) : null}
              {detailName ? (
                <>
                  <IconChevronRight
                    size={13}
                    className="text-fg-muted hidden shrink-0 sm:block"
                    aria-hidden="true"
                  />
                  {r2ObjectKey ? (
                    <Link
                      to="/r2/$bucketId"
                      params={{ bucketId: detailName }}
                      search={{ prefix: "" }}
                      className="text-fg-secondary hidden max-w-52 truncate hover:underline sm:inline"
                    >
                      {detailName}
                    </Link>
                  ) : (
                    <span className="text-fg hidden max-w-52 truncate font-medium sm:inline">
                      {detailName}
                    </span>
                  )}
                </>
              ) : null}
              {r2ObjectKey ? (
                <>
                  <IconChevronRight
                    size={13}
                    className="text-fg-muted hidden shrink-0 sm:block"
                    aria-hidden="true"
                  />
                  <span className="text-fg hidden max-w-52 truncate font-medium sm:inline">
                    {r2ObjectKey}
                  </span>
                </>
              ) : null}
            </nav>
          </div>

          <div className="flex shrink-0 items-center gap-1">
            <Button
              variant="secondary"
              size="sm"
              aria-label={t("shell.commandPalette")}
              onClick={() => {
                setPaletteQuery("");
                setPaletteOpen(true);
              }}
              className="text-fg-muted gap-1.5"
            >
              <IconCommand size={14} />
              <span className="hidden md:inline">⌘K</span>
            </Button>
            <Link
              to="/platform"
              className="text-fg-secondary hover:bg-subtle hover:text-fg inline-flex h-8 items-center gap-1.5 rounded-md px-2.5 text-xs font-medium"
            >
              <IconRefresh size={15} />
              <span className="hidden sm:inline">
                {t("shell.systemStatus")}
              </span>
            </Link>
            <a
              href="https://open-compute.dev"
              target="_blank"
              rel="noreferrer"
              className="text-fg-secondary hover:bg-subtle hover:text-fg inline-flex h-8 items-center gap-1.5 rounded-md px-2.5 text-xs font-medium"
            >
              <IconLifebuoy size={15} />
              <span className="hidden sm:inline">{t("shell.support")}</span>
            </a>
          </div>
        </header>

        <main className="min-w-0 flex-1 px-4 py-6 sm:px-6 sm:py-8">
          <div className="mx-auto w-full max-w-7xl">
            {accounts.isSuccess &&
            !accounts.isFetching &&
            (accounts.data?.length ?? 0) === 0 ? (
              <div className="border-line bg-surface mx-auto grid max-w-lg gap-4 rounded-xl border p-6 text-center">
                <div className="grid gap-1.5">
                  <h1 className="text-fg text-lg font-semibold">
                    No instances available
                  </h1>
                  <p className="text-fg-muted text-sm">
                    No accessible open-compute instances were returned. Register
                    or start an instance with the ocd CLI, then refresh.
                  </p>
                </div>
                <CodeViewer
                  code="ocd instance setup --name my-instance --config ./compute.toml --data-dir ./data --yes"
                  language="bash"
                  copy
                />
                <div className="flex justify-center">
                  <Button
                    variant="primary"
                    onClick={() => void accounts.refetch()}
                  >
                    <IconRefresh size={15} />
                    Refresh instances
                  </Button>
                </div>
              </div>
            ) : (
              children
            )}
          </div>
        </main>
      </div>

      <Dialog
        open={createInstanceOpen}
        onOpenChange={setCreateInstanceOpen}
        size="lg"
        title="Create an instance"
        description="Instances are isolated open-compute deployments, each with its own data directory and authority. Set one up with the ocd CLI, then select it here."
      >
        <div className="grid gap-4">
          <CodeViewer
            code="ocd instance setup --name my-instance --config ./compute.toml --data-dir ./data --yes"
            language="bash"
            copy
          />
          <a
            href="https://open-compute.dev/docs/get-started/"
            target="_blank"
            rel="noreferrer"
            className="text-link inline-flex items-center gap-1 text-sm font-medium hover:underline"
          >
            Instance setup guide
            <IconArrowUpRight size={14} />
          </a>
        </div>
      </Dialog>

      <Dialog
        open={paletteOpen}
        onOpenChange={setPaletteOpen}
        size="md"
        title={t("shell.commandPalette")}
        description="Jump to any product page or action."
      >
        <div className="grid gap-3">
          <SearchInput
            aria-label="Filter commands"
            placeholder="Type a product or action…"
            value={paletteQuery}
            onChange={setPaletteQuery}
            autoFocus
          />
          <div
            role="listbox"
            aria-label="Commands"
            className="grid max-h-80 gap-1 overflow-y-auto"
          >
            {paletteCommands.length > 0 ? (
              paletteCommands.map((entry) => {
                const Icon = entry.icon;
                return (
                  <button
                    key={entry.id}
                    type="button"
                    role="option"
                    aria-selected={false}
                    onClick={() => {
                      setPaletteOpen(false);
                      entry.run();
                    }}
                    className="hover:bg-subtle flex w-full cursor-pointer items-center justify-between gap-3 rounded-lg px-3 py-2 text-left text-sm"
                  >
                    <span className="flex min-w-0 items-center gap-2.5">
                      <Icon size={16} className="text-fg-muted shrink-0" />
                      <span className="text-fg truncate font-medium">
                        {entry.label}
                      </span>
                    </span>
                    <span className="text-fg-muted shrink-0 font-mono text-xs">
                      {entry.subtitle}
                    </span>
                  </button>
                );
              })
            ) : (
              <p className="text-fg-muted py-6 text-center text-sm">
                No matching commands.
              </p>
            )}
          </div>
        </div>
      </Dialog>
    </div>
  );
}
