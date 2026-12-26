import type { QueryClient } from "@tanstack/react-query";
import {
  createRootRouteWithContext,
  Outlet,
  redirect,
  useRouterState,
} from "@tanstack/react-router";
import { AppShell } from "../components/layout/app-shell";
import { EmptyState, ErrorState } from "../components/ui/empty-state";
import { LoadingState } from "../components/ui/spinner";
import type { AuthContextValue } from "../lib/operator-auth";

export interface RouterContext {
  queryClient: QueryClient;
  auth: AuthContextValue;
}

export const Route = createRootRouteWithContext<RouterContext>()({
  beforeLoad: ({ context, location }) => {
    const isLogin = location.pathname === "/login";
    if (!context.auth.token && !isLogin) {
      throw redirect({ to: "/login" });
    }
    if (context.auth.token && isLogin) {
      throw redirect({ to: "/" });
    }
  },
  pendingComponent: () => (
    <div className="p-6">
      <LoadingState rows={3} />
    </div>
  ),
  errorComponent: ({ error }) => (
    <div className="p-6">
      <ErrorState error={error} />
    </div>
  ),
  notFoundComponent: () => (
    <div className="p-6">
      <EmptyState
        title="Page not found"
        description="The requested dashboard page does not exist."
      />
    </div>
  ),
  component: RootLayout,
});

function RootLayout() {
  const pathname = useRouterState({
    select: (state) => state.location.pathname,
  });

  if (pathname === "/login") {
    return <Outlet />;
  }

  return (
    <AppShell>
      <Outlet />
    </AppShell>
  );
}
