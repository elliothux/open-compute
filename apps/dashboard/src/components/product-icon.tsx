import {
  IconActivity,
  IconApi,
  IconBox,
  IconBrowser,
  IconClock,
  IconCloudComputing,
  IconCode,
  IconCpu,
  IconDatabase,
  IconFile,
  IconFolder,
  IconGitBranch,
  IconKey,
  IconLayersSubtract,
  IconMessage2,
  IconPhoto,
  IconPlugConnected,
  IconSearch,
  IconServer,
  IconSparkles,
  IconStack2,
  IconVectorTriangle,
} from "@tabler/icons-react";

export type ProductName =
  | "Workers"
  | "Durable Objects"
  | "KV"
  | "D1"
  | "R2"
  | "Queues"
  | "Workflows"
  | "Cron Triggers"
  | "Cache"
  | "Images"
  | "Vectorize"
  | "AI Search"
  | "Dynamic Workers"
  | "Static Assets"
  | "Service Bindings"
  | "Artifacts"
  | "Containers"
  | "Browser Run"
  | "Observability"
  | "API Explorer"
  | "Platform"
  | "LogTail";

export interface ProductIconProps {
  className?: string;
  size?: number;
}

const iconByProduct: Record<ProductName, typeof IconCode> = {
  Workers: IconCode,
  "Durable Objects": IconCpu,
  KV: IconKey,
  D1: IconDatabase,
  R2: IconFolder,
  Queues: IconMessage2,
  Workflows: IconGitBranch,
  "Cron Triggers": IconClock,
  Cache: IconLayersSubtract,
  Images: IconPhoto,
  Vectorize: IconVectorTriangle,
  "AI Search": IconSearch,
  "Dynamic Workers": IconStack2,
  "Static Assets": IconFile,
  "Service Bindings": IconPlugConnected,
  Artifacts: IconBox,
  Containers: IconCloudComputing,
  "Browser Run": IconBrowser,
  Observability: IconActivity,
  "API Explorer": IconApi,
  Platform: IconServer,
  LogTail: IconSparkles,
};

export function ProductIcon({
  product,
  size = 18,
  className,
}: { product: ProductName } & ProductIconProps) {
  const Icon = iconByProduct[product];
  return <Icon size={size} className={className} aria-hidden="true" />;
}

export function productIcon(product: ProductName) {
  function BoundProductIcon(props: ProductIconProps) {
    return <ProductIcon product={product} {...props} />;
  }
  return BoundProductIcon;
}
