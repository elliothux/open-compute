import { IconApi, IconArrowRight, IconServer } from "@tabler/icons-react";
import { useQuery } from "@tanstack/react-query";
import { createFileRoute, Link } from "@tanstack/react-router";
import { ProductIcon } from "../components/product-icon";
import { Badge } from "../components/ui/badge";
import { Card, CardContent } from "../components/ui/card";
import { PageHeader, Section } from "../components/ui/empty-state";
import { supportedProducts } from "../lib/navigation-store";
import { useAuth } from "../lib/operator-auth";
import { capabilityQuery } from "../lib/query-keys";

export const Route = createFileRoute("/")({
  component: AccountHomePage,
});

function AccountHomePage() {
  const { client, instanceId } = useAuth();
  const capabilities = useQuery(capabilityQuery(client, instanceId));
  const aiSearchEnabled = Boolean(capabilities.data?.configuration.ai_search);
  const browserSessions =
    capabilities.data?.limits["browser.max_sessions"] ?? 0;

  return (
    <div className="grid gap-8">
      <PageHeader
        title="Account home"
        description="Manage compute, storage, and AI resources on this open-compute installation."
        actions={
          capabilities.data ? (
            <div className="flex flex-wrap items-center gap-2">
              <Badge tone="accent">Release {capabilities.data.release}</Badge>
              <Badge tone="neutral">CF {capabilities.data.cf_version}</Badge>
              {browserSessions > 0 ? (
                <Badge tone="success">
                  Browser Run ({browserSessions} sessions)
                </Badge>
              ) : null}
            </div>
          ) : null
        }
      />

      <Section
        title="Build"
        description="Choose a product to create or manage resources."
      >
        <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
          {supportedProducts.map((product) => {
            const gated =
              product.href === "/ai-search" &&
              capabilities.data !== undefined &&
              !aiSearchEnabled;
            return (
              <Card
                key={product.href}
                className="hover:border-line-strong overflow-hidden transition-colors"
              >
                <Link
                  to={product.href as "/"}
                  className="hover:bg-subtle/60 flex h-full min-h-26 gap-3.5 p-4 transition-colors"
                >
                  <span className="bg-accent-soft text-accent-text flex size-9 shrink-0 items-center justify-center rounded-lg">
                    <ProductIcon product={product.icon} size={20} />
                  </span>
                  <span className="grid min-w-0 flex-1 content-start gap-1">
                    <span className="text-fg flex items-center gap-2 font-semibold">
                      <span className="truncate">{product.name}</span>
                      {gated ? (
                        <Badge tone="warning">Unconfigured</Badge>
                      ) : null}
                    </span>
                    <span className="text-fg-muted text-xs leading-relaxed">
                      {product.description}
                    </span>
                  </span>
                </Link>
              </Card>
            );
          })}
        </div>
      </Section>

      <Section
        title="Operate"
        description="Inspect platform health, logs, and capability-scoped management APIs."
      >
        <div className="grid gap-3 sm:grid-cols-2">
          <Card className="hover:border-line-strong overflow-hidden transition-colors">
            <Link
              to="/explorer"
              className="hover:bg-subtle/60 flex items-center justify-between gap-3 p-4"
            >
              <div className="flex items-center gap-3">
                <span className="bg-info-soft text-info flex size-9 shrink-0 items-center justify-center rounded-lg">
                  <IconApi size={19} />
                </span>
                <div>
                  <div className="text-fg font-semibold">OpenAPI Explorer</div>
                  <div className="text-fg-muted text-xs">
                    Containers, Artifacts, Browser Run, and capability-scoped v4
                    operations.
                  </div>
                </div>
              </div>
              <IconArrowRight size={16} className="text-fg-muted shrink-0" />
            </Link>
          </Card>

          <Card className="hover:border-line-strong overflow-hidden transition-colors">
            <Link
              to="/platform"
              className="hover:bg-subtle/60 flex items-center justify-between gap-3 p-4"
            >
              <div className="flex items-center gap-3">
                <span className="bg-success-soft text-success flex size-9 shrink-0 items-center justify-center rounded-lg">
                  <IconServer size={19} />
                </span>
                <div>
                  <div className="text-fg font-semibold">Platform Status</div>
                  <div className="text-fg-muted text-xs">
                    Scheduler controls, artifact cache GC, image capacity, and
                    upgrade check.
                  </div>
                </div>
              </div>
              <IconArrowRight size={16} className="text-fg-muted shrink-0" />
            </Link>
          </Card>
        </div>
      </Section>

      {instanceId ? (
        <Card>
          <CardContent className="text-fg-muted flex flex-wrap items-center justify-between gap-2 py-3 text-xs">
            <span>Active Instance ID</span>
            <code className="text-fg font-mono">{instanceId}</code>
          </CardContent>
        </Card>
      ) : null}
    </div>
  );
}
