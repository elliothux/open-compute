import {
  IconBook,
  IconBrandGithubFilled,
  IconWorld,
} from "@tabler/icons-react";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
import { useEffect, useState, type FormEvent } from "react";
import { APIError } from "@open-compute/sdk";
import { BrandLogo } from "../components/brand-logo";
import { ProductIcon, type ProductName } from "../components/product-icon";
import { Alert } from "../components/ui/alert";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { useI18n } from "../lib/i18n-store";
import { createManagementClient } from "../lib/management-client";
import { mintSessionFromAdmin, useAuth } from "../lib/operator-auth";

export const Route = createFileRoute("/login")({
  component: LoginPage,
});

const capabilityScenes = [
  "deploy",
  "worker-apis",
  "bindings",
  "extensions",
  "operate",
] as const;

const sloganWords = [
  "for AI apps",
  "for agentic workflows",
  "for edge workloads",
  "for AI-native builders",
] as const;

const showcaseProducts: readonly ProductName[] = [
  "Workers",
  "Durable Objects",
  "KV",
  "D1",
  "R2",
  "Queues",
  "Workflows",
  "Cron Triggers",
  "Cache",
  "Images",
  "Vectorize",
  "AI Search",
  "Dynamic Workers",
  "Static Assets",
  "Service Bindings",
  "Artifacts",
  "LogTail",
];

function useTypewriter(
  words: readonly string[],
  typeDelay = 100,
  pauseDelay = 1000,
  deleteDelay = 60,
): string {
  const [wordIndex, setWordIndex] = useState(0);
  const [visibleLength, setVisibleLength] = useState(0);
  const [erasing, setErasing] = useState(false);

  useEffect(() => {
    const word = words[wordIndex] ?? "";
    const atEdge = erasing
      ? visibleLength === 0
      : visibleLength === word.length;
    const delay =
      atEdge && !erasing ? pauseDelay : erasing ? deleteDelay : typeDelay;
    const timer = window.setTimeout(() => {
      if (!erasing && visibleLength >= word.length) {
        setErasing(true);
      } else if (erasing && visibleLength <= 0) {
        setErasing(false);
        setWordIndex((current) => (current + 1) % words.length);
      } else {
        setVisibleLength((current) => current + (erasing ? -1 : 1));
      }
    }, delay);
    return () => window.clearTimeout(timer);
  }, [
    deleteDelay,
    erasing,
    pauseDelay,
    typeDelay,
    visibleLength,
    wordIndex,
    words,
  ]);

  return words[wordIndex]?.slice(0, visibleLength) ?? "";
}

function LoginPage() {
  const { setSession, clearAuth } = useAuth();
  const { t } = useI18n();
  const navigate = useNavigate();
  const [tokenInput, setTokenInput] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [pending, setPending] = useState(false);
  const [scene] = useState(
    () =>
      capabilityScenes[Math.floor(Math.random() * capabilityScenes.length)] ??
      "deploy",
  );
  const typedWord = useTypewriter(sloganWords);

  useEffect(() => {
    document.title = "open-compute dashboard";
  }, []);

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    setError(null);
    setPending(true);
    try {
      const trimmed = tokenInput.trim();
      if (!trimmed) {
        setError("Enter an admin token to continue.");
        return;
      }
      const session = await mintSessionFromAdmin(trimmed);
      const nextClient = createManagementClient(session.session_token);
      const accounts = await nextClient.accounts.list();
      const instance = accounts.result[0];
      if (instance?.id === undefined) {
        throw new Error("No accessible instance was returned.");
      }
      setSession(session.session_token, instance.id);
      await navigate({ to: "/" });
    } catch (caught) {
      clearAuth();
      if (caught instanceof APIError) {
        setError(caught.message);
      } else if (caught instanceof Error) {
        setError(caught.message);
      } else {
        setError("Unable to verify the admin token.");
      }
    } finally {
      setPending(false);
    }
  }

  return (
    <div className="bg-canvas relative grid min-h-dvh lg:grid-cols-[minmax(0,520px)_minmax(0,1fr)]">
      <section className="border-line bg-surface flex w-full flex-col px-6 py-10 sm:px-10 lg:border-r lg:px-12">
        <div className="mx-auto w-full max-w-md">
          <BrandLogo variant="wordmark" />
        </div>
        <div className="mx-auto grid w-full max-w-md flex-1 content-center gap-7 py-10">
          <h1 className="text-fg text-xl font-semibold">{t("login.title")}</h1>
          <form className="grid gap-4" onSubmit={(e) => void handleSubmit(e)}>
            <Input
              id="token"
              label={t("login.tokenLabel")}
              type="password"
              autoComplete="off"
              value={tokenInput}
              onChange={(event) => setTokenInput(event.target.value)}
              placeholder="Paste operator admin token"
              autoFocus
            />
            {error ? <Alert tone="danger">{error}</Alert> : null}
            <Button
              type="submit"
              variant="primary"
              size="lg"
              className="w-full"
              disabled={pending}
            >
              {pending ? t("login.verifying") : t("login.submit")}
            </Button>
          </form>
          <nav
            aria-label="open-compute resources"
            className="grid grid-cols-3 gap-2"
          >
            <a
              className="border-line text-fg hover:bg-subtle flex h-9 items-center justify-center gap-2 rounded-lg border px-2 text-sm transition-colors"
              href="https://github.com/elliothux/open-compute"
              target="_blank"
              rel="noreferrer"
            >
              <IconBrandGithubFilled size={16} />
              GitHub
            </a>
            <a
              className="border-line text-fg hover:bg-subtle flex h-9 items-center justify-center gap-2 rounded-lg border px-2 text-sm transition-colors"
              href="https://open-compute.dev"
              target="_blank"
              rel="noreferrer"
            >
              <IconWorld size={16} />
              Website
            </a>
            <a
              className="border-line text-fg hover:bg-subtle flex h-9 items-center justify-center gap-2 rounded-lg border px-2 text-sm transition-colors"
              href="https://open-compute.dev/docs/"
              target="_blank"
              rel="noreferrer"
            >
              <IconBook size={16} />
              Docs
            </a>
          </nav>
        </div>
        <div
          className="mx-auto w-full max-w-md"
          aria-label="Cloudflare compatibility"
        >
          <p className="text-fg-muted mb-2.5 text-xs font-medium">
            Cloudflare compatibility
          </p>
          <div className="overflow-hidden [mask-image:linear-gradient(to_right,transparent,black_24px,black_calc(100%_-_24px),transparent)]">
            <div className="login-marquee__track flex w-max gap-6">
              {[0, 1].map((dup) => (
                <div
                  key={dup}
                  aria-hidden={dup === 1 ? true : undefined}
                  className="flex gap-6"
                >
                  {showcaseProducts.map((product) => (
                    <span
                      key={product}
                      className="text-fg flex h-8 shrink-0 items-center gap-1.5 text-sm"
                    >
                      <ProductIcon
                        product={product}
                        size={15}
                        className="text-fg-muted"
                      />
                      <span className="whitespace-nowrap">{product}</span>
                    </span>
                  ))}
                </div>
              ))}
            </div>
          </div>
        </div>
      </section>

      <section className="relative hidden overflow-hidden lg:flex lg:flex-col lg:justify-end">
        <img
          src={`${import.meta.env.BASE_URL}assets/capabilities/${scene}.webp`}
          alt=""
          className="absolute inset-0 h-full w-full object-cover"
          draggable={false}
        />
        <div aria-hidden="true" className="bg-login-overlay absolute inset-0" />
        <div className="relative z-10 grid gap-4 p-12 xl:p-16">
          <h2 className="text-[clamp(26px,2.6vw,44px)] leading-[1.15] font-normal text-white">
            The open-source cloud
            <span className="text-login-accent block pt-1 font-mono whitespace-nowrap">
              [{typedWord}
              <span className="login-slogan__caret" aria-hidden="true" />]
            </span>
            on your infrastructure.
          </h2>
          <p className="text-login-muted max-w-120 text-sm leading-snug">
            Run a complete Cloudflare Workers-compatible platform on your own
            hardware with one Rust-powered binary.
          </p>
        </div>
      </section>
    </div>
  );
}
